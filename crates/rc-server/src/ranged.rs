//! Crossbow and trident: loading, throwing, returning and the spin attack.

use rc_protocol::Uuid;
use rc_world::ItemStack;

use crate::combat::Mark;
use crate::entity::{Entity, Kind};
use crate::missiles::{Arrow, level_of};
use crate::mobs::distance;
use crate::packets::{Meta, sound};
use crate::player::GameMode;
use crate::props::Prop;
use crate::server::Server;
use crate::world::Pid;

/// Speeds of arrows and rockets from a crossbow
const ARROW: f64 = 3.15;
const ROCKET: f64 = 1.6;
/// Angle between the projectiles of a multishot in degrees
const FAN: f64 = 10.0;
/// Ticks until a trident can be thrown
const AIMED: u64 = 10;
/// Damage of a thrown trident and of a spin attack
pub const PRONGS: f64 = 8.0;
/// Ticks a spin attack lasts
const SPIN: u64 = 20;

/// What sets a thrown trident apart from an arrow
#[derive(Clone, Copy, Debug)]
pub struct Trident {
    pub owner: Uuid,
    pub loyalty: u8,
    /// It has hit someone or something and injures nobody anymore.
    pub spent: bool,
    /// It flies back through walls.
    pub returning: bool,
}

/// Rotates `v` around the unit vector `axis`.
fn rotate(v: [f64; 3], axis: [f64; 3], degrees: f64) -> [f64; 3] {
    let (sin, cos) = degrees.to_radians().sin_cos();
    let dot: f64 = (0..3).map(|i| v[i] * axis[i]).sum();
    let cross = |i: usize| {
        let (a, b) = ((i + 1) % 3, (i + 2) % 3);
        axis[a] * v[b] - axis[b] * v[a]
    };
    std::array::from_fn(|i| v[i] * cos + cross(i) * sin + axis[i] * dot * (1.0 - cos))
}

/// Ticks until a crossbow is loaded
fn effort(quick: i32) -> u64 {
    ((1.25 - 0.25 * f64::from(quick)).max(0.0) * 20.0) as u64
}

impl Server {
    /// The use button was released.
    pub fn release(&mut self, pid: Pid) {
        let Some((since, offhand)) = self.players[pid].drawing else { return };
        match self.data.item(self.players[pid].hand(offhand).id).short_name() {
            "bow" => self.release_bow(pid),
            "trident" if self.world.tick >= since + AIMED => self.release_trident(pid, offhand),
            _ => {}
        }
    }

    // ---- Crossbow --------------------------------------------------------------------

    /// Shoots a loaded crossbow or begins to load it.
    pub fn use_crossbow(&mut self, pid: Pid, offhand: bool) {
        let charged = self.players[pid].hand(offhand).charged();
        if !charged.is_empty() {
            self.shoot_crossbow(pid, offhand, charged);
        } else if self.players[pid].mode == GameMode::Creative || self.ammunition(pid, true).is_some() {
            self.players[pid].drawing = Some((self.world.tick, offhand));
            self.show_consuming(pid);
        }
    }

    pub fn tick_crossbow(&mut self, pid: Pid) {
        let Some((since, offhand)) = self.players[pid].drawing else { return };
        let crossbow = self.players[pid].hand(offhand);
        if self.data.item(crossbow.id).short_name() != "crossbow" || crossbow.is_empty() {
            return;
        }
        let quick = level_of(crossbow, "quick_charge");
        let (held, full) = (self.world.tick - since, effort(quick));
        let pos = self.players[pid].pos;
        let mark = |share: u64| held == (full * share).div_ceil(10).max(1);
        if mark(2) {
            let name = match quick {
                ..=0 => "loading_start".to_owned(),
                level => format!("quick_charge_{}", level.min(3)),
            };
            self.sound(&format!("item.crossbow.{name}"), sound::PLAYERS, pos, 0.5, 1.0);
        }
        if mark(5) && quick <= 0 {
            self.sound("item.crossbow.loading_middle", sound::PLAYERS, pos, 0.5, 1.0);
        }
        if held >= full.max(1) && crossbow_empty(self.players[pid].hand(offhand)) && self.load(pid, offhand) {
            let pitch = 1.0 / (self.rng.f32() * 0.5 + 1.0) + 0.2;
            self.sound("item.crossbow.loading_end", sound::PLAYERS, pos, 1.0, pitch);
        }
    }

    /// Puts a projectile into the crossbow. Further ones of a multishot cost nothing.
    fn load(&mut self, pid: Pid, offhand: bool) -> bool {
        let creative = self.players[pid].mode == GameMode::Creative;
        let slot = self.ammunition(pid, true);
        if slot.is_none() && !creative {
            return false;
        }
        let plain = ItemStack::new(self.data.item_id("arrow").unwrap_or(0), 1);
        let player = &mut self.players[pid];
        let first = slot.map_or(plain, |slot| player.items[slot].with_count(1));
        if let Some(slot) = slot.filter(|_| !creative) {
            player.items[slot].split(1);
        }
        let shots = 1 + 2 * level_of(player.hand(offhand), "multishot").clamp(0, 5) as usize;
        let mut charge = vec![first; shots];
        for (i, item) in charge.iter_mut().enumerate() {
            item.set_ghost(creative || i > 0 || item.is_ghost());
        }
        player.hand_mut(offhand).set_charged(&charge);
        true
    }

    fn shoot_crossbow(&mut self, pid: Pid, offhand: bool, charge: Vec<ItemStack>) {
        let player = &mut self.players[pid];
        player.hand_mut(offhand).set_charged(&[]);
        let crossbow = player.hand(offhand).clone();
        let (owner, pos, eyes, aim) = (player.entity, player.pos, player.eyes(), player.direction());
        let (yaw, up) = (f64::from(player.yaw).to_radians(), f64::from(player.pitch - 90.0).to_radians());
        let up = [-yaw.sin() * up.cos(), -up.sin(), yaw.cos() * up.cos()];
        let rocket = |item: &ItemStack| rc_data::data().item(item.id).short_name() == "firework_rocket";
        let speed = if charge.iter().any(rocket) { ROCKET } else { ARROW };
        let pierce = level_of(&crossbow, "piercing").clamp(0, 127) as u8;
        for (i, mut item) in charge.into_iter().enumerate() {
            // The first flies straight ahead, the others fan out to both sides.
            let side = if i % 2 == 1 { 1.0 } else { -1.0 };
            let aim = rotate(aim, up, side * i.div_ceil(2) as f64 * FAN);
            let flying = rocket(&item);
            let keep = !item.is_ghost();
            item.set_ghost(false);
            if flying {
                let velocity = self.scatter_aim(aim, speed);
                self.launch_rocket(owner, item, [eyes[0], eyes[1] - 0.15, eyes[2]], velocity, None, true);
            } else {
                let kind =
                    if self.data.item(item.id).short_name() == "spectral_arrow" { "spectral_arrow" } else { "arrow" };
                let arrow = Arrow { damage: 2.0, critical: true, keep, pierce, crossbow: true, ..Arrow::default() };
                self.hurl(owner, kind, item, [eyes[0], eyes[1] - 0.1, eyes[2]], aim, (speed, 1.0), Some(arrow));
            }
            let pitch = match i {
                0 => 1.0,
                i => 1.0 / (self.rng.f32() * 0.5 + 1.8) + if i % 2 == 1 { 0.63 } else { 0.43 },
            };
            self.sound("item.crossbow.shoot", sound::PLAYERS, pos, 1.0, pitch);
            self.wear_hand(pid, offhand, if flying { 3 } else { 1 });
        }
    }

    /// Direction with the usual small error, as a velocity
    fn scatter_aim(&mut self, aim: [f64; 3], speed: f64) -> [f64; 3] {
        aim.map(|v| (v + 0.017_227_5 * (self.rng.f64() - self.rng.f64())) * speed)
    }

    // ---- Trident ---------------------------------------------------------------------

    /// Can this trident be raised? Riptide only works in water or rain.
    pub fn raise_trident(&mut self, pid: Pid, offhand: bool) {
        let trident = self.players[pid].hand(offhand);
        if trident.fragile() || level_of(trident, "riptide") > 0 && !self.is_wet(pid) {
            return;
        }
        self.players[pid].drawing = Some((self.world.tick, offhand));
        self.show_consuming(pid);
    }

    fn release_trident(&mut self, pid: Pid, offhand: bool) {
        let riptide = level_of(self.players[pid].hand(offhand), "riptide");
        let blocked = riptide > 0 && (!self.is_wet(pid) || self.players[pid].vehicle.is_some());
        if blocked || self.players[pid].hand(offhand).fragile() {
            return;
        }
        self.wear_hand(pid, offhand, 1);
        let pos = self.players[pid].pos;
        if riptide > 0 {
            // The client computes the leap by itself, here it is only allowed.
            let player = &mut self.players[pid];
            player.budget += 40.0 * (1.5 + 0.75 * f64::from(riptide - 1));
            player.soar.spin = Some(self.world.tick + SPIN);
            self.show_spin(pid);
            let name = format!("item.trident.riptide_{}", riptide.min(3));
            self.sound(&name, sound::PLAYERS, pos, 1.0, 1.0);
            return;
        }
        let player = &self.players[pid];
        let item = player.hand(offhand).with_count(1);
        let trident = Trident {
            owner: player.profile.id,
            loyalty: level_of(&item, "loyalty").clamp(0, 127) as u8,
            spent: false,
            returning: false,
        };
        let keep = player.mode != GameMode::Creative;
        let arrow = Arrow { damage: PRONGS, keep, trident: Some(trident), ..Arrow::default() };
        self.launch(pid, "trident", item, (2.5, 0.0), Some(arrow), None);
        self.consume(pid, offhand);
        self.sound("item.trident.throw", sound::PLAYERS, pos, 1.0, 1.0);
    }

    /// Lets a trident with loyalty return. `None` if it keeps flying normally, otherwise whether it
    /// stays in the world.
    pub fn recall(&mut self, index: usize, entity: &mut Entity) -> Option<bool> {
        let age = entity.age;
        let Kind::Missile(missile) = &mut entity.kind else { return None };
        let arrow = missile.arrow.as_mut()?;
        let trident = arrow.trident.as_mut()?;
        trident.spent |= arrow.stuck.is_some_and(|(_, since)| age > since + 4);
        if trident.loyalty == 0 || !trident.spent {
            return None;
        }
        let owner = self.players.iter().find(|(_, p)| p.profile.id == trident.owner).map(|(pid, _)| pid)?;
        if !self.players[owner].present() {
            let item = std::mem::take(&mut missile.item);
            if arrow.keep {
                self.scatter(entity.pos, item);
            }
            return Some(false);
        }
        let (pull, started) = (f64::from(trident.loyalty) * 0.05, !trident.returning);
        (trident.returning, arrow.stuck) = (true, None);
        let goal = self.players[owner].eyes();
        let way: [f64; 3] = std::array::from_fn(|i| goal[i] - entity.pos[i]);
        let length = distance(goal, entity.pos).max(1e-6);
        entity.pos[1] += way[1] * 0.3 * pull;
        entity.velocity = std::array::from_fn(|i| entity.velocity[i] * 0.95 + way[i] / length * pull);
        entity.pos = std::array::from_fn(|i| entity.pos[i] + entity.velocity[i]);
        entity.velocity = entity.velocity.map(|v| v * 0.99);
        if started {
            entity.set_resting(false);
            let meta = entity.metadata();
            self.tracker.emit(entity.cell, &meta);
            self.sound("item.trident.return", sound::PLAYERS, entity.pos, 10.0, 1.0);
        }
        self.rehome(index, entity);
        Some(true)
    }

    /// Lightning strikes where a trident with channeling hits during a thunderstorm.
    pub fn channel(&mut self, item: &ItemStack, at: [f64; 3]) {
        let block = crate::mobs::block_at(at);
        let open = self.world.surface(block.x, block.z).is_some_and(|top| top <= block.y + 1);
        if level_of(item, "channeling") <= 0 || self.level.thunder < 0.9 || !open {
            return;
        }
        self.sound("item.trident.thunder", sound::WEATHER, at, 5.0, 1.0);
        self.lightning(at);
    }

    /// A lightning bolt: it hurts and ignites everyone around it.
    pub fn lightning(&mut self, at: [f64; 3]) {
        if self.spawn_prop(Prop::Lightning, at, 0.0).is_none() {
            return;
        }
        let area = crate::motion::Aabb {
            min: [at[0] - 3.0, at[1] - 3.0, at[2] - 3.0],
            max: [at[0] + 3.0, at[1] + 9.0, at[2] + 3.0],
        };
        for index in self.mobs_near(area) {
            self.hurt_mob(index, "lightning_bolt", 5.0, None);
            self.ignite_mob(index, 160);
        }
        for pid in self.players_near(area) {
            self.hurt(pid, "lightning_bolt", 5.0, None);
            if let Some(player) = self.players.get_mut(pid).filter(|p| p.mode.mortal()) {
                player.fire = player.fire.max(160);
            }
        }
    }

    // ---- Spin attack -----------------------------------------------------------------

    /// Flings the player like a drill into whoever is in the way.
    pub fn tick_spin(&mut self, pid: Pid) {
        let player = &self.players[pid];
        let Some(until) = player.soar.spin else { return };
        let back: [f64; 3] = std::array::from_fn(|i| player.before[i] - player.pos[i]);
        let body = player.body();
        let behind = body.shifted(back);
        let path = crate::motion::Aabb {
            min: std::array::from_fn(|i| body.min[i].min(behind.min[i])),
            max: std::array::from_fn(|i| body.max[i].max(behind.max[i])),
        };
        let other = self.players_near(path).into_iter().find(|other| *other != pid).map(Mark::Player);
        let victim = other.or_else(|| self.mobs_near(path).first().map(|index| Mark::Mob(*index)));
        if let Some(victim) = victim {
            let allowed = match victim {
                Mark::Player(other) => self.may_duel(Some(pid), other),
                Mark::Mob(_) => true,
            };
            if allowed {
                self.strike(victim, "player_attack", PRONGS as f32, pid);
            }
        }
        if victim.is_some() || self.world.tick >= until {
            let Some(player) = self.players.get_mut(pid) else { return };
            player.soar.spin = None;
            self.show_spin(pid);
        }
    }

    /// Clients only spin once the server says so.
    fn show_spin(&mut self, pid: Pid) {
        self.show_consuming(pid);
        let player = &mut self.players[pid];
        let flags = player.hand_flags();
        player.out.send(Meta::new(player.entity).byte(8, flags).finish());
    }
}

fn crossbow_empty(item: &ItemStack) -> bool {
    item.charged().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multishots_fan_out_evenly() {
        let ahead = [0.0, 0.0, 1.0];
        let left = rotate(ahead, [0.0, 1.0, 0.0], FAN);
        let right = rotate(ahead, [0.0, 1.0, 0.0], -FAN);
        assert!((left[0] + right[0]).abs() < 1e-12 && (left[2] - right[2]).abs() < 1e-12);
        assert!((left[0].atan2(left[2]).to_degrees() - FAN).abs() < 1e-9);
        assert_eq!([0, 1, 3, 5, 9].map(effort), [25, 20, 10, 0, 0]);
    }
}
