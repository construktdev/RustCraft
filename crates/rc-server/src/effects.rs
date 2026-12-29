//! Status effects from food, potions and commands.
//!
//! What an effect changes about attributes is in the game data. Here is only what happens beyond
//! that every tick or once.

use rc_data::raw::{Consumed, Dose};
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::item::Potion;

use crate::motion::Aabb;
use crate::packets::{self, Buf, Meta, sound};
use crate::player::{Player, WIDTH};
use crate::server::Server;
use crate::world::Pid;

/// Duration of an effect without end
pub const ENDLESS: i32 = -1;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Effect {
    pub id: i32,
    /// Level starting at 0
    pub level: u8,
    /// Remaining ticks or [`ENDLESS`]
    pub ticks: i32,
    pub ambient: bool,
    pub particles: bool,
    pub icon: bool,
}

impl Effect {
    pub fn new((id, ticks, level): Dose) -> Self {
        Self { id, level, ticks, ambient: false, particles: true, icon: true }
    }

    fn left(&self) -> i64 {
        if self.ticks == ENDLESS { i64::MAX } else { i64::from(self.ticks) }
    }

    pub fn flags(&self) -> u8 {
        u8::from(self.ambient) | u8::from(self.particles) << 1 | u8::from(self.icon) << 2
    }
}

/// Modifier of an attribute: ID, amount, operation
pub type Modifier = (String, f64, u8);

/// All effects of a player. Of several of the same kind the strongest applies, a weaker one with a
/// longer duration continues hidden.
#[derive(Clone, Debug, Default)]
pub struct Effects(Vec<Effect>);

impl Effects {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn active(&self) -> impl Iterator<Item = &Effect> {
        self.0.iter().filter(|e| !self.0.iter().any(|o| o.id == e.id && o.level > e.level))
    }

    /// Level of an effect, 0 = none
    #[inline]
    pub fn level(&self, name: &str) -> i32 {
        if self.0.is_empty() {
            return 0;
        }
        let kinds = &rc_data::data().effects;
        let found = self.active().find(|e| kinds[e.id as usize].name == name);
        found.map_or(0, |e| i32::from(e.level) + 1)
    }

    /// `false` if an effect at least as strong and long already exists.
    pub fn insert(&mut self, new: Effect) -> bool {
        if self.0.iter().any(|e| e.id == new.id && e.level >= new.level && e.left() >= new.left()) {
            return false;
        }
        self.0.retain(|e| e.id != new.id || e.level > new.level || e.left() > new.left());
        self.0.push(new);
        true
    }

    fn remove(&mut self, id: i32) -> bool {
        let before = self.0.len();
        self.0.retain(|e| e.id != id);
        self.0.len() != before
    }

    /// Counts down the time and returns the kinds for which something expired.
    fn age(&mut self) -> Vec<i32> {
        let mut ended = Vec::new();
        self.0.retain_mut(|e| {
            if e.ticks != ENDLESS {
                e.ticks -= 1;
            }
            let keep = e.ticks != 0;
            if !keep {
                ended.push(e.id);
            }
            keep
        });
        ended
    }

    pub fn modifiers(&self, attribute: &str) -> Vec<Modifier> {
        let kinds = &rc_data::data().effects;
        let mut out = Vec::new();
        for effect in self.active() {
            let kind = &kinds[effect.id as usize];
            for (_, amount, operation) in kind.attributes.iter().filter(|(name, ..)| name == attribute) {
                let amount = amount * f64::from(u16::from(effect.level) + 1);
                out.push((format!("minecraft:effect.{}", kind.name), amount, *operation));
            }
        }
        out
    }

    pub fn to_nbt(&self) -> Vec<Nbt> {
        let kinds = &rc_data::data().effects;
        let tag = |e: &Effect| {
            Compound::new()
                .with("id", format!("minecraft:{}", kinds[e.id as usize].name).as_str())
                .with("amplifier", e.level as i8)
                .with("duration", e.ticks)
                .with("ambient", e.ambient)
                .with("show_particles", e.particles)
                .with("show_icon", e.icon)
        };
        self.0.iter().map(|e| Nbt::Compound(tag(e))).collect()
    }

    pub fn from_nbt(list: &[Nbt]) -> Self {
        let mut out = Self::default();
        for tag in list.iter().filter_map(Nbt::as_compound) {
            let Some(id) = tag.string("id").and_then(|name| rc_data::data().effect_id(name)) else { continue };
            let flag = |key: &str, default: bool| tag.int(key).map_or(default, |v| v != 0);
            let ticks = tag.int("duration").unwrap_or(0) as i32;
            if ticks > 0 || ticks == ENDLESS {
                out.insert(Effect {
                    id,
                    level: tag.int("amplifier").unwrap_or(0) as u8,
                    ticks,
                    ambient: flag("ambient", false),
                    particles: flag("show_particles", true),
                    icon: flag("show_icon", true),
                });
            }
        }
        out
    }
}

impl Player {
    /// Applies all modifiers from effects to an attribute.
    pub fn affected(&self, attribute: &str, base: f64) -> f64 {
        if self.effects.is_empty() {
            return base;
        }
        let modifiers = self.effects.modifiers(attribute);
        let sum = |operation: u8| modifiers.iter().filter(|m| m.2 == operation).map(|m| m.1).sum::<f64>();
        let factor: f64 = modifiers.iter().filter(|m| m.2 == 2).map(|m| 1.0 + m.1).product();
        (base + sum(0)) * (1.0 + sum(1)) * factor
    }

    pub fn max_health(&self) -> f32 {
        self.affected("max_health", f64::from(crate::player::MAX_HEALTH)) as f32
    }

    pub fn heal(&mut self, amount: f32) {
        self.health = (self.health + amount).min(self.max_health());
    }

    /// Colors of the particles surrounding the player
    pub fn swirl(&self) -> Vec<i32> {
        let kinds = &rc_data::data().effects;
        let visible = self.effects.active().filter(|e| e.particles);
        // Effects from the surroundings are almost transparent.
        visible.map(|e| kinds[e.id as usize].color & 0xFF_FFFF | if e.ambient { 38 << 24 } else { -1 << 24 }).collect()
    }
}

impl Server {
    /// Gives an effect. `share` reduces instant effects at the edge of a potion cloud.
    pub fn add_effect(&mut self, pid: Pid, effect: Effect, share: f64, source: Option<Pid>) -> bool {
        let Some(kind) = self.data.effects.get(effect.id as usize) else { return false };
        if !self.is_alive(pid) {
            return false;
        }
        if kind.instant {
            let amount = |base: i32| (share * f64::from(base << effect.level.min(20)) + 0.5).floor() as f32;
            let player = &mut self.players[pid];
            match kind.name.as_str() {
                "instant_health" => player.heal(amount(4)),
                "saturation" => {
                    let points = i32::from(effect.level) + 1;
                    player.food = (player.food + points).min(20);
                    player.saturation = (player.saturation + points as f32 * 2.0).min(player.food as f32);
                }
                "instant_damage" => {
                    let magic = if source.is_some() { "indirect_magic" } else { "magic" };
                    return self.hurt(pid, magic, amount(6), source);
                }
                _ => {}
            }
            return true;
        }
        let player = &mut self.players[pid];
        if !player.effects.insert(effect) {
            return false;
        }
        if kind.name == "absorption" {
            player.absorption = player.absorption.max(4.0 * f32::from(u16::from(effect.level) + 1));
        }
        self.publish_effect(pid, effect.id);
        true
    }

    pub fn remove_effect(&mut self, pid: Pid, id: i32) -> bool {
        let removed = self.players.get_mut(pid).is_some_and(|p| p.effects.remove(id));
        if removed {
            self.publish_effect(pid, id);
        }
        removed
    }

    pub fn clear_effects(&mut self, pid: Pid) -> usize {
        let Some(player) = self.players.get(pid) else { return 0 };
        let kinds: Vec<i32> = player.effects.active().map(|e| e.id).collect();
        kinds.iter().filter(|id| self.remove_effect(pid, **id)).count()
    }

    /// Informs the player and all viewers of a change.
    fn publish_effect(&mut self, pid: Pid, id: i32) {
        let player = &mut self.players[pid];
        let packet = match player.effects.active().find(|e| e.id == id) {
            Some(effect) => packets::effect(player.entity, effect),
            None => packets::remove_effect(player.entity, id),
        };
        player.out.send(packet);
        player.health = player.health.min(player.max_health());
        player.absorption = player.absorption.min(player.affected("max_absorption", 0.0) as f32);
        self.update_abilities(pid);
        self.update_attributes(pid);
        let view = self.swirl_packet(pid);
        self.players[pid].out.send(view.clone());
        self.tracker.emit_from(&mut self.players, pid, &view);
    }

    fn swirl_packet(&self, pid: Pid) -> Buf {
        let player = &self.players[pid];
        let ambient = !player.effects.is_empty() && player.effects.active().all(|e| e.ambient);
        Meta::new(player.entity).byte(0, player.visible_flags()).swirl(&player.swirl()).boolean(11, ambient).finish()
    }

    /// Sends all effects to a freshly connected or respawned client.
    pub fn resend_effects(&mut self, pid: Pid) {
        self.update_abilities(pid);
        let player = &mut self.players[pid];
        if player.effects.is_empty() {
            return;
        }
        let list: Vec<Buf> = player.effects.active().map(|e| packets::effect(player.entity, e)).collect();
        list.into_iter().for_each(|packet| player.out.send(packet));
        let view = self.swirl_packet(pid);
        self.players[pid].out.send(view);
    }

    /// Attributes that depend only on effects.
    pub fn update_abilities(&mut self, pid: Pid) {
        let health = f64::from(crate::player::MAX_HEALTH);
        let soul = self.players[pid].soul;
        let haste = if soul > 0 { 0.0405 + 0.0105 * f64::from(soul - 1) } else { 0.0 };
        let values = [
            ("movement_speed", 0.1, haste),
            ("max_health", health, 0.0),
            ("max_absorption", 0.0, 0.0),
            ("safe_fall_distance", 3.0, 0.0),
            ("luck", 0.0, 0.0),
        ];
        self.send_attributes(pid, &values);
    }

    /// Lets effects act and age for one tick.
    pub fn tick_effects(&mut self, pid: Pid) {
        let player = &self.players[pid];
        if player.effects.is_empty() {
            return;
        }
        let tick = self.world.tick;
        // Each level halves the interval between two bursts.
        let due = |effect: &Effect, base: i32| {
            let gap = base.checked_shr(u32::from(effect.level)).unwrap_or(0);
            let left = if effect.ticks == ENDLESS { (tick % 1_000_000) as i32 } else { effect.ticks };
            gap == 0 || left % gap == 0
        };
        let active: Vec<Effect> = player.effects.active().copied().collect();
        for effect in active {
            if !self.is_alive(pid) {
                return;
            }
            let player = &mut self.players[pid];
            match self.data.effects[effect.id as usize].name.as_str() {
                "regeneration" if due(&effect, 50) => player.heal(1.0),
                "poison" if due(&effect, 25) && player.health > 1.0 => _ = self.hurt(pid, "magic", 1.0, None),
                "wither" if due(&effect, 40) => _ = self.hurt(pid, "wither", 1.0, None),
                "hunger" => player.exhaust(0.005 * f32::from(u16::from(effect.level) + 1)),
                "bad_omen" if tick.is_multiple_of(20) => self.portend(pid, effect.level),
                "raid_omen" if effect.ticks == 1 => _ = self.start_raid(pid, i32::from(effect.level) + 1),
                "absorption" if player.absorption <= 0.0 => _ = self.remove_effect(pid, effect.id),
                _ => {}
            }
        }
        let Some(player) = self.players.get_mut(pid) else { return };
        for id in player.effects.age() {
            self.publish_effect(pid, id);
        }
    }

    // ---- Consumption -------------------------------------------------------------------

    /// Consequences of food and potions.
    pub fn apply_consumed(&mut self, pid: Pid, consumed: &[Consumed], potion: Option<Potion>) {
        for result in consumed {
            match result {
                Consumed::Apply(doses, chance) => {
                    if self.rng.f32() < *chance {
                        for dose in doses {
                            self.add_effect(pid, Effect::new(*dose), 1.0, None);
                        }
                    }
                }
                Consumed::Remove(ids) => ids.iter().for_each(|id| _ = self.remove_effect(pid, *id)),
                Consumed::RemoveAll => _ = self.clear_effects(pid),
                Consumed::Teleport => self.teleport_nearby(pid),
            }
        }
        for dose in potion.into_iter().flat_map(|p| p.doses) {
            self.add_effect(pid, Effect::new(dose), 1.0, None);
        }
    }

    /// Teleports someone to a random solid place nearby.
    fn teleport_nearby(&mut self, pid: Pid) {
        let ([x, y, z], yaw, pitch) = (self.players[pid].pos, self.players[pid].yaw, self.players[pid].pitch);
        for _ in 0..16 {
            let (x, z) = (x + (self.rng.f64() - 0.5) * 16.0, z + (self.rng.f64() - 0.5) * 16.0);
            let top = (y as i32 + self.rng.below(16) as i32 - 8)
                .clamp(self.world.dim.min_y() + 1, self.world.dim.max_y() - 1);
            let solid = |y: i32| {
                let state = self.world.get(BlockPos::new(x.floor() as i32, y, z.floor() as i32));
                state.is_some_and(|state| !self.data.collision(state).is_empty())
            };
            let Some(floor) = (self.world.dim.min_y()..top).rev().find(|y| solid(*y)) else { continue };
            let target = [x, f64::from(floor + 1), z];
            let body = Aabb::standing(target, WIDTH, 1.8);
            let wet = body.blocks().any(|pos| self.data.fluid[usize::from(self.world.block(pos))] != 0);
            if wet || self.world.collides(body) {
                continue;
            }
            self.wake(pid);
            self.teleport(pid, target, yaw, pitch);
            self.sound("item.chorus_fruit.teleport", sound::PLAYERS, target, 1.0, 1.0);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stronger_effects_hide_longer_ones() {
        let mut effects = Effects::default();
        assert!(effects.insert(Effect::new((1, 600, 0))));
        assert!(!effects.insert(Effect::new((1, 300, 0))), "shorter and equally strong");
        assert!(effects.insert(Effect::new((1, 2, 2))));
        assert!(effects.insert(Effect::new((5, ENDLESS, 0))));
        let levels = |e: &Effects| e.active().map(|e| (e.id, e.level)).collect::<Vec<_>>();
        assert_eq!(levels(&effects), [(1, 2), (5, 0)]);
        assert!(effects.age().is_empty());
        assert_eq!(effects.age(), [1]);
        // Now the longer, weaker one resurfaces.
        assert_eq!(effects.active().map(|e| (e.id, e.level, e.ticks)).collect::<Vec<_>>(), [(1, 0, 598), (5, 0, -1)]);
        assert!(effects.insert(Effect::new((1, ENDLESS, 3))));
        assert_eq!(effects.0.len(), 2, "everything weaker and shorter is replaced");
        assert!(effects.remove(1) && !effects.remove(1));
    }
}
