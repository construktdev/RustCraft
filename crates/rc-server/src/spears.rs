//! Spears: the quick jab, the lunge that follows it and the charge with a lowered spear.
//!
//! How far and how hard a spear stabs is in the game data. A jab hits everyone in line at once. A
//! charge hurts through speed alone: whoever stands still with a lowered spear injures nobody.

use rc_data::raw::Spear;
use rc_world::ItemStack;

use crate::boss;
use crate::combat::Mark;
use crate::entity::Kind;
use crate::missiles::level_of;
use crate::motion::Aabb;
use crate::packets::{self, sound};
use crate::play::Aim;
use crate::player::GameMode;
use crate::server::Server;
use crate::world::Pid;

/// Bonus on the hitbox, since both sides keep moving
const LAG: f64 = 0.15;
/// A jab may come this many ticks before the weapon is ready.
const EARLY: f32 = 5.0;
/// A charge hits the same victim again after this many ticks.
const CONTACT: u64 = 10;
/// Push of every hit that pushes at all
const PUSH: f64 = 0.4;
/// Push of a lunge per level
const LUNGE: f64 = 0.458;

/// What a hit with a spear does
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Thrust {
    harm: bool,
    push: bool,
    unhorse: bool,
}

/// What a lowered spear still does after `held` ticks. `own` is the speed of the attacker in the
/// direction of view, `closing` that at which both approach each other, in blocks per second.
fn thrust(spear: &Spear, held: u32, own: f64, closing: f64) -> Thrust {
    let within = |(ticks, speed): (u32, f32), actual: f64| held <= ticks && actual >= f64::from(speed);
    Thrust { harm: within(spear.harm, closing), push: within(spear.push, own), unhorse: within(spear.unhorse, own) }
}

/// Damage of a charge before enchantments
fn momentum(spear: &Spear, closing: f64) -> f32 {
    1.0 + (closing * f64::from(spear.factor)).floor() as f32
}

fn along(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|i| a[i] * b[i]).sum()
}

impl Server {
    /// Everyone in line with the held spear, the nearest first
    fn skewered(&self, pid: Pid, spear: &Spear) -> Vec<(Mark, i32)> {
        let player = &self.players[pid];
        let (eyes, aim) = (player.eyes(), player.direction());
        let far = f64::from(if player.mode == GameMode::Creative { spear.reach[2] } else { spear.reach[1] });
        let margin = f64::from(spear.margin) + LAG;
        let far = self.world.raycast(eyes, aim, far, Aim::Solid).map_or(far, |hit| hit.distance);
        let to: [f64; 3] = std::array::from_fn(|i| eyes[i] + aim[i] * far);
        let path =
            Aabb { min: std::array::from_fn(|i| eyes[i].min(to[i])), max: std::array::from_fn(|i| eyes[i].max(to[i])) }
                .grown([margin; 3]);
        let players = self.players_near(path).into_iter().filter(|other| *other != pid).map(|other| {
            let other_player = &self.players[other];
            (Mark::Player(other), other_player.entity, other_player.vehicle, other_player.body())
        });
        let others = self.mobs_near(path).into_iter().chain(self.props_near(path)).filter_map(|index| {
            let entity = self.entities.get(index)?;
            Some((Mark::Mob(index), entity.id, entity.vehicle, entity.body()))
        });
        let mut found: Vec<_> = players
            .chain(others)
            // Neither the own mount nor whoever sits on it too is in the way.
            .filter(|(_, id, seat, _)| player.vehicle.is_none_or(|own| own != *id && *seat != Some(own)))
            .filter_map(|(mark, id, _, body)| {
                let (distance, _) = body.grown([margin; 3]).ray(eyes, aim, far)?;
                (distance + margin >= f64::from(spear.reach[0])).then_some((distance, mark, id))
            })
            .collect();
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        found.into_iter().map(|(_, mark, id)| (mark, id)).collect()
    }

    /// Runs the spear into a victim. `false` if it had no effect.
    fn impale(&mut self, pid: Pid, offhand: bool, (mark, id): (Mark, i32), damage: f32, what: Thrust) -> bool {
        match mark {
            Mark::Player(victim) => {
                if !self.is_alive(victim) || !self.may_duel(Some(pid), victim) || !self.is_alive(pid) {
                    return false;
                }
            }
            Mark::Mob(index) => {
                // An earlier victim may have taken this one along.
                let Some(entity) = self.entities.get(index).filter(|entity| entity.id == id) else { return false };
                if matches!(entity.kind, Kind::Prop(_)) {
                    if what.harm && self.players[pid].mode.may_build() {
                        self.hit_prop(index, Some(pid), damage);
                    }
                    return what.harm;
                }
            }
        }
        let weapon = self.players[pid].hand(offhand).clone();
        if what.harm {
            let mut damage = damage + self.foul(&weapon, mark);
            if let Mark::Mob(index) = mark
                && let Some(entity) = self.entities.get(index)
                && matches!(&entity.kind, Kind::Mob(mob) if mob.species.name == "ender_dragon")
            {
                damage = boss::softened(damage, false);
            }
            if !self.strike(mark, "spear", damage, pid) {
                return false;
            }
        }
        if self.players.get(pid).is_none() {
            return true;
        }
        if what.push {
            let yaw = f64::from(self.players[pid].yaw).to_radians();
            let strength = PUSH + 0.5 * f64::from(level_of(&weapon, "knockback"));
            self.repel(mark, [-yaw.sin(), yaw.cos()], strength);
        }
        if what.unhorse {
            self.unhorse(mark);
        }
        if what.harm {
            self.aftermath(&weapon, mark);
            self.wear_hand(pid, offhand, 1);
        }
        what.harm || what.push || what.unhorse
    }

    // ---- Jab -------------------------------------------------------------------------

    /// The attack key with a spear in the hand.
    pub fn stab(&mut self, pid: Pid) {
        let tick = self.world.tick;
        let player = &self.players[pid];
        let weapon = player.hand(false).clone();
        let info = self.data.item(weapon.id);
        let Some(spear) = info.spear.as_ref().filter(|_| !weapon.is_empty()) else { return };
        if !player.present() || player.drawing.is_some() {
            return;
        }
        let speed = player.affected("attack_speed", f64::from(4.0 + info.attack_speed)) as f32;
        let delay = 20.0 / speed.max(0.1);
        let waited = tick.saturating_sub(player.last_attack) as f32 + 0.5;
        if waited + EARLY < delay {
            return;
        }
        let charge = (waited / delay).clamp(0.0, 1.0);
        let force = player.affected("attack_damage", f64::from(1.0 + info.attack_damage)).max(0.0) as f32;
        let damage = force * (0.2 + charge * charge * 0.8) + sharpness(&weapon) * charge;
        self.players[pid].last_attack = tick;
        self.spear_sound(pid, &spear.sounds[0]);
        let mut hit = false;
        for victim in self.skewered(pid, spear) {
            if self.players.get(pid).is_none_or(|p| !p.present()) {
                return;
            }
            hit |= self.impale(pid, false, victim, damage, Thrust { harm: true, push: true, unhorse: false });
        }
        if self.players.get(pid).is_none_or(|p| !p.present()) {
            return;
        }
        if hit {
            self.players[pid].exhaust(0.1);
            let pos = self.players[pid].pos;
            self.sound(&spear.sounds[2], sound::PLAYERS, pos, 1.0, 1.0);
        }
        self.lunge(pid, level_of(&weapon, "lunge"));
    }

    /// The enchantment of the same name carries the attacker along with their jab, hit or not.
    fn lunge(&mut self, pid: Pid, level: i32) {
        let player = &self.players[pid];
        let full = player.food > 6 || player.mode == GameMode::Creative;
        let swims = player.body().blocks().any(|pos| {
            let state = self.world.block(pos);
            self.data.fluid[usize::from(state)] == 1 || self.world.waterlogged(state)
        });
        if level <= 0 || !full || swims || player.vehicle.is_some() || player.soar.gliding > 0 {
            return;
        }
        let strength = LUNGE * f64::from(level);
        let [x, _, z] = player.direction();
        // The push replaces the motion of the client, a jump should go on nevertheless.
        let rise = if player.ground { 0.0 } else { player.motion()[1] };
        let old = player.impulse.unwrap_or([0.0, rise, 0.0]);
        let pos = player.pos;
        let player = &mut self.players[pid];
        player.impulse = Some([old[0] + x * strength, old[1], old[2] + z * strength]);
        player.exhaust(4.0 * level as f32);
        self.wear_hand(pid, false, 1);
        self.sound(&format!("item.spear.lunge_{}", level.min(3)), sound::PLAYERS, pos, 1.0, 1.0);
    }

    // ---- Charge ----------------------------------------------------------------------

    /// Lowers the spear for a charge.
    pub fn lower_spear(&mut self, pid: Pid, offhand: bool) {
        let player = &mut self.players[pid];
        let Some(spear) = &self.data.item(player.hand(offhand).id).spear else { return };
        player.drawing = Some((self.world.tick, offhand));
        player.contacts.clear();
        self.show_consuming(pid);
        self.spear_sound(pid, &spear.sounds[1]);
    }

    /// Drives a lowered spear into whoever gets in the way.
    pub fn tick_spear(&mut self, pid: Pid) {
        let tick = self.world.tick;
        let player = &self.players[pid];
        let Some((since, offhand)) = player.drawing else { return };
        let weapon = player.hand(offhand).clone();
        let Some(spear) = self.data.item(weapon.id).spear.as_ref().filter(|_| !weapon.is_empty()) else { return };
        let Some(held) = (tick - since).checked_sub(u64::from(spear.delay)) else { return };
        let held = u32::try_from(held).unwrap_or(u32::MAX);
        if !player.present() || held > spear.harm.0.max(spear.push.0).max(spear.unhorse.0) {
            return;
        }
        let aim = player.direction();
        let own = along(aim, player.motion()) * 20.0;
        let mut hit = false;
        for (mark, id) in self.skewered(pid, spear) {
            if self.players.get(pid).is_none_or(|p| !p.present()) {
                return;
            }
            if self.players[pid].contacts.iter().any(|(other, until)| *other == id && tick < *until) {
                continue;
            }
            let theirs = match mark {
                Mark::Player(other) => self.players.get(other).map(|p| p.motion()),
                Mark::Mob(index) => self.entities.get(index).map(|e| e.velocity),
            };
            let closing = (own - along(aim, theirs.unwrap_or_default()) * 20.0).max(0.0);
            let what = thrust(spear, held, own, closing);
            if !(what.harm || what.push || what.unhorse) {
                continue;
            }
            let contacts = &mut self.players[pid].contacts;
            contacts.retain(|(_, until)| tick < *until);
            contacts.push((id, tick + CONTACT));
            hit |= self.impale(pid, offhand, (mark, id), momentum(spear, closing) + sharpness(&weapon), what);
        }
        if hit && let Some(player) = self.players.get(pid) {
            let pos = player.pos;
            self.sound(&spear.sounds[2], sound::PLAYERS, pos, 1.0, 1.0);
        }
    }

    /// Sound for others. The one acting hears it through their own prediction.
    fn spear_sound(&mut self, pid: Pid, name: &str) {
        if let Some(id) = self.sound_id(name) {
            let pos = self.players[pid].pos;
            let packet = packets::sound(id, sound::PLAYERS, pos, 1.0, 1.0, self.rng.next_u64() as i64);
            self.tracker.emit_from(&mut self.players, pid, &packet);
        }
    }
}

/// Additional damage against everyone
pub fn sharpness(weapon: &ItemStack) -> f32 {
    match level_of(weapon, "sharpness") {
        ..=0 => 0.0,
        level => 0.5 * level as f32 + 0.5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_charge_loses_its_force_over_time() {
        let spear = Spear { factor: 0.95, harm: (225, 4.6), push: (135, 5.1), unhorse: (50, 11.0), ..Spear::default() };
        let all = |held, speed| {
            let Thrust { harm, push, unhorse } = thrust(&spear, held, speed, speed);
            [harm, push, unhorse]
        };
        assert_eq!(all(0, 4.0), [false, false, false], "walking is not enough");
        assert_eq!(all(0, 5.6), [true, true, false], "sprinting");
        assert_eq!(all(50, 12.0), [true, true, true], "on horseback");
        assert_eq!(all(51, 12.0), [true, true, false]);
        assert_eq!(all(136, 12.0), [true, false, false]);
        assert_eq!(all(226, 12.0), [false, false, false]);
        // Whoever runs towards a waiting spear injures themselves too.
        assert!(thrust(&spear, 0, 0.0, 5.6).harm);
        assert_eq!((momentum(&spear, 5.6), momentum(&spear, 20.5)), (6.0, 20.0));
    }
}
