//! Combat, damage, death and explosions.

use rc_data::state_flags;
use rc_protocol::{BlockPos, Text};
use rc_world::{ChunkPos, Dim, ItemStack};
use rustc_hash::FxHashSet;

use crate::dragon::softened;
use crate::effects::Effects;
use crate::entity::Kind;
use crate::flight::Soar;
use crate::inventory::{ARMOR, OFFHAND};
use crate::missiles::level_of;
use crate::mobs::Foe;
use crate::motion::Aabb;
use crate::packets::{self, sound};
use crate::play::Aim;
use crate::player::{GameMode, MAX_HEALTH, Player};
use crate::server::Server;
use crate::spears::sharpness;
use crate::stats::Criterion;
use crate::vibrations::frequency;
use crate::world::Pid;

/// Bonus on the reach of attacks, since both players keep moving
const REACH_TOLERANCE: f64 = 1.5;
/// A hit protects from further ones for this long, in ticks
const PROTECTED: u64 = 10;
/// An attacker still counts as a contributor for this long, in ticks
const BLAME: u64 = 100;
/// Fall height from which a mace smashes, and from which it does so heavily
const SMASH: f64 = 1.5;
const HEAVY: f64 = 5.0;
/// Radius around the victim of a mace in which everyone is pushed away
const TREMOR: f64 = 3.5;
/// Attacks that hurt whoever leads them at thorns
const PRICKED: [&str; 7] = ["player_attack", "mob_attack", "mace_smash", "spear", "arrow", "trident", "sting"];

/// Who is hit: a player or another creature
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Player(Pid),
    Mob(usize),
}

/// Who or what is behind an explosion
pub enum Blame {
    Nobody,
    Player(String),
    Mob(Foe),
    /// A bed or respawn anchor in the wrong dimension
    Place,
}

impl Server {
    pub fn is_alive(&self, pid: Pid) -> bool {
        self.players.get(pid).is_some_and(Player::alive)
    }

    // ---- Attack ----------------------------------------------------------------------

    /// Performs a hit against players or creatures.
    pub fn strike(&mut self, target: Mark, kind: &str, amount: f32, by: Pid) -> bool {
        if !self.board.counting {
            return self.land(target, kind, amount, by);
        }
        let vigor = |server: &Self| match target {
            Mark::Player(victim) => server.players.get(victim).map_or(0.0, |player| player.health),
            Mark::Mob(index) => match server.entities.get(index).map(|entity| &entity.kind) {
                Some(Kind::Mob(mob)) => mob.health.max(0.0),
                _ => 0.0,
            },
        };
        let before = vigor(self);
        let hit = self.land(target, kind, amount, by);
        let harm = (before - vigor(self)).max(0.0);
        self.count(by, Criterion::Custom("damage_dealt"), (harm * 10.0).round() as i32);
        hit
    }

    fn land(&mut self, target: Mark, kind: &str, amount: f32, by: Pid) -> bool {
        match target {
            Mark::Player(victim) => self.hurt(victim, kind, amount, Some(by)),
            Mark::Mob(index) => {
                let source = self.players.get(by).map(|p| p.entity);
                let target = self.entities.get(index).map(|e| e.id);
                let hit = self.hurt_mob(index, kind, amount, source);
                if hit && let Some(target) = target {
                    self.rally(by, target);
                }
                hit
            }
        }
    }

    pub fn attack(&mut self, pid: Pid, target: i32) {
        let victim = match self.entities.by_id(target) {
            Some(index) => Mark::Mob(index),
            None => match self.players.by_entity(target).filter(|v| *v != pid) {
                Some(victim) => Mark::Player(victim),
                None => return,
            },
        };
        let me = &self.players[pid];
        if !me.hand(false).is_empty() && self.data.item(me.hand(false).id).spear.is_some() {
            // Spears only stab, see `stab`.
            return;
        }
        let foul = self.foul(me.hand(false), victim);
        let (body, cell) = match victim {
            Mark::Player(victim) => {
                let them = &self.players[victim];
                if !them.alive() || !(self.config.pvp && self.level.rules.pvp) || !self.may_harm(pid, victim) {
                    return;
                }
                (them.body(), them.cell)
            }
            Mark::Mob(index) => {
                let Some(entity) = self.entities.get(index) else { return };
                let Kind::Mob(mob) = &entity.kind else {
                    let reach = if me.mode == GameMode::Creative { 5.0 } else { 3.0 } + REACH_TOLERANCE;
                    let within = me.present() && entity.body().grown([0.4; 3]).distance(me.eyes()) <= reach;
                    if within && me.mode != GameMode::Spectator && self.deflect(pid, index) {
                        return;
                    }
                    let Some(entity) = self.entities.get(index) else { return };
                    let me = &self.players[pid];
                    let near = me.present() && me.mode.may_build() && entity.body().distance(me.eyes()) <= reach;
                    if near && matches!(entity.kind, Kind::Prop(_)) {
                        let force = 1.0 + self.data.item(me.hand(false).id).attack_damage;
                        self.players[pid].last_attack = self.world.tick;
                        self.hit_prop(index, Some(pid), force, false);
                    }
                    return;
                };
                if !mob.alive() {
                    return;
                }
                (entity.body(), Some(entity.cell))
            }
        };
        let reach = if me.mode == GameMode::Creative { 5.0 } else { 3.0 } + REACH_TOLERANCE;
        if !me.present() || body.distance(me.eyes()) > reach {
            return;
        }
        if let Mark::Player(victim) = victim {
            let mut allowed = true;
            self.with_plugins(|plugin, server| allowed &= plugin.on_attack(server, pid, victim));
            if !allowed || !self.is_alive(pid) || !self.is_alive(victim) {
                return;
            }
        }

        let tick = self.world.tick;
        let me = &self.players[pid];
        let weapon = me.hand(false).clone();
        let info = self.data.item(weapon.id);
        let name = info.short_name();
        let armed = !weapon.is_empty();
        let (extra, speed) = if armed { (info.attack_damage, info.attack_speed) } else { (0.0, 0.0) };
        let force = me.affected("attack_damage", f64::from(1.0 + extra)).max(0.0) as f32;
        let delay = 20.0 / (me.affected("attack_speed", f64::from(4.0 + speed)) as f32).max(0.1);
        let charge = (((tick - me.last_attack.min(tick)) as f32 + 0.5) / delay).clamp(0.0, 1.0);
        let bonus = (sharpness(&weapon) + foul) * charge;
        let mut damage = force * (0.2 + charge * charge * 0.8);
        let strong = charge > 0.9;
        let feet = self.world.block(me.block());
        let floating = self.data.fluid[usize::from(feet)] != 0 || self.tables.of(self.data, feet).climbable;
        let charged = strong && me.sprinting;
        let blind = me.effects.level("blindness") > 0;
        let critical = strong && !me.sprinting && !me.ground && me.fall > 0.0 && !floating && !blind;
        let sweeping = strong && !charged && !critical && me.ground && name.ends_with("_sword");
        let height = me.fall;
        let smash = name == "mace" && height > SMASH && me.soar.gliding == 0;
        if smash {
            damage += plunge(height, me.enchantment(&weapon, "density"));
        }
        if critical {
            damage *= 1.5;
        }
        damage += bonus;
        if let Mark::Mob(index) = victim
            && let Some(entity) = self.entities.get(index)
            && matches!(&entity.kind, Kind::Mob(mob) if mob.species.name == "ender_dragon")
        {
            // Clients report which part of the body was hit.
            damage = softened(damage, (1..=2).contains(&(target - entity.id)));
        }
        let knock = me.enchantment(&weapon, "knockback") + i32::from(charged);
        let edge = me.enchantment(&weapon, "sweeping_edge");
        let (pos, yaw) = (me.pos, f64::from(me.yaw).to_radians());
        let forward = [-yaw.sin(), yaw.cos()];

        self.players[pid].last_attack = tick;
        self.players[pid].exhaust(0.1);
        if !self.strike(victim, if smash { "mace_smash" } else { "player_attack" }, damage, pid) {
            self.sound("entity.player.attack.nodamage", sound::PLAYERS, pos, 1.0, 1.0);
            return;
        }
        if knock > 0 {
            self.repel(victim, forward, f64::from(knock) * 0.5);
        }
        self.aftermath(&weapon, victim);
        if smash {
            self.smash(pid, victim, height, level_of(&weapon, "wind_burst"));
        }
        let effect = match () {
            () if charged => "knockback",
            () if critical => "crit",
            () if sweeping => "sweep",
            () if strong => "strong",
            () => "weak",
        };
        self.sound(&format!("entity.player.attack.{effect}"), sound::PLAYERS, pos, 1.0, 1.0);
        if let Some(cell) = cell {
            for kind in [critical.then_some(1), (bonus > 0.0).then_some(2)].into_iter().flatten() {
                self.tracker.emit(cell, &packets::animate(target, kind));
            }
        }
        if sweeping {
            let area = body.grown([1.0, 0.25, 1.0]);
            let splash = 1.0 + damage * edge as f32 / (edge + 1) as f32;
            for other in self.players_near(area) {
                let near = |p: &Player| (0..3).map(|i| (p.pos[i] - pos[i]).powi(2)).sum::<f64>() < 9.0;
                let duel = self.config.pvp && self.level.rules.pvp;
                if duel && other != pid && victim != Mark::Player(other) && near(&self.players[other]) {
                    self.hurt(other, "player_attack", splash, Some(pid));
                }
            }
            for other in self.mobs_near(area) {
                if victim != Mark::Mob(other) {
                    self.strike(Mark::Mob(other), "player_attack", splash, pid);
                }
            }
        }
        if self.players.get(pid).is_some() {
            // Weapons wear by 1, misused tools by 2.
            let made_for_it = name.ends_with("_sword") || matches!(name, "mace" | "trident") || info.tool.is_none();
            self.wear_hand(pid, false, if made_for_it { 1 } else { 2 });
        }
    }

    /// Additional damage of a weapon made for this kind of victim
    pub fn foul(&self, weapon: &ItemStack, victim: Mark) -> f32 {
        let Mark::Mob(index) = victim else { return 0.0 };
        let Some(Kind::Mob(mob)) = self.entities.get(index).map(|e| &e.kind) else { return 0.0 };
        let aquatic = self.data.tag("minecraft:entity_type", "minecraft:sensitive_to_impaling");
        let level = |applies: bool, name: &str| if applies { level_of(weapon, name) } else { 0 };
        let levels = level(mob.species.undead, "smite")
            + level(mob.species.arthropod, "bane_of_arthropods")
            + level(aquatic.contains(&mob.species.kind), "impaling");
        2.5 * levels as f32
    }

    /// What enchantments do to a victim beyond the damage
    pub fn aftermath(&mut self, weapon: &ItemStack, victim: Mark) {
        let flame = level_of(weapon, "fire_aspect") * 80;
        let bane = level_of(weapon, "bane_of_arthropods");
        match victim {
            Mark::Player(victim) => {
                if flame > 0
                    && self.level.rules.fire_damage
                    && let Some(them) = self.players.get_mut(victim)
                {
                    them.ignite(flame);
                }
            }
            Mark::Mob(index) => {
                if flame > 0 {
                    self.ignite_mob(index, flame);
                }
                if bane > 0
                    && let Some(Kind::Mob(mob)) = self.entities.get_mut(index).map(|e| &mut e.kind)
                    && mob.species.arthropod
                {
                    mob.lame = mob.lame.max(30 + self.rng.below(10 * bane as u32) as i32);
                }
            }
        }
    }

    /// Pushes whoever was hit.
    pub fn repel(&mut self, victim: Mark, direction: [f64; 2], strength: f64) {
        match victim {
            Mark::Player(victim) => self.push(victim, direction, strength),
            Mark::Mob(index) => self.push_mob(index, direction, strength),
        }
    }

    /// Share of the armor that the weapon of this attacker ignores
    pub fn breach(&self, attacker: Option<Pid>) -> f32 {
        let attacker = attacker.and_then(|pid| self.players.get(pid));
        attacker.map_or(0.0, |a| 0.15 * level_of(a.hand(false), "breach") as f32)
    }

    /// A mace came down from above: it catches the fall of its owner and shakes everyone around.
    fn smash(&mut self, pid: Pid, victim: Mark, height: f64, gale: i32) {
        let target = match victim {
            Mark::Player(victim) => self.players.get(victim).map(|p| (p.pos, p.ground, p.entity)),
            Mark::Mob(index) => self.entities.get(index).map(|e| (e.pos, e.ground, e.id)),
        };
        let tick = self.world.tick;
        let Some(player) = self.players.get_mut(pid) else { return };
        let (own, at) = (player.entity, player.pos);
        let [x, _, z] = player.motion();
        // Falling further only counts from here.
        (player.fall, player.airborne, player.impulse) = (0.0, 0, None);
        player.soar.gust = Some((at[1], tick));
        player.out.send(packets::motion(own, [x, 0.01, z]));
        let name = match target {
            Some((_, true, _)) if height > HEAVY => "item.mace.smash_ground_heavy",
            Some((_, true, _)) => "item.mace.smash_ground",
            _ => "item.mace.smash_air",
        };
        self.sound(name, sound::PLAYERS, at, 1.0, 1.0);
        if let Some((center, true, target)) = target {
            self.shake(pid, center, target, if height > HEAVY { 2.0 } else { 1.0 });
        }
        if gale > 0 {
            let force = match gale {
                1 => 1.2,
                2 => 1.75,
                3 => 2.2,
                level => 1.5 + 0.35 * f64::from(level - 1),
            };
            self.whirl(at, Some(pid), (TREMOR as f32, force));
        }
    }

    /// Lifts everyone around the victim of a mace off their feet.
    fn shake(&mut self, pid: Pid, center: [f64; 3], target: i32, weight: f64) {
        let ground =
            BlockPos::new(center[0].floor() as i32, (center[1] - 0.2).floor() as i32, center[2].floor() as i32);
        self.tracker.emit(ChunkPos::of(ground), &packets::level_event(2013, ground, 750));
        let area = Aabb { min: center.map(|v| v - TREMOR), max: center.map(|v| v + TREMOR) };
        let lift = |pos: [f64; 3], steady: f64| {
            let away: [f64; 3] = std::array::from_fn(|i| pos[i] - center[i]);
            let distance = away.iter().map(|v| v * v).sum::<f64>().sqrt();
            let strength = (TREMOR - distance) * 0.7 * weight * (1.0 - steady).max(0.0);
            (strength > 0.0).then(|| {
                let length = distance.max(1e-6);
                [away[0] / length * strength, 0.7, away[2] / length * strength]
            })
        };
        for index in self.mobs_near(area) {
            let Some(entity) = self.entities.get(index).filter(|e| e.id != target) else { continue };
            let Kind::Mob(mob) = &entity.kind else { continue };
            if self.owned_by(mob, pid) {
                continue;
            }
            let Some(push) = lift(entity.pos, mob.species.steady) else { continue };
            let Some(entity) = self.entities.get_mut(index) else { continue };
            entity.velocity = std::array::from_fn(|i| entity.velocity[i] + push[i]);
            entity.set_resting(false);
            let packet = packets::motion(entity.id, entity.velocity);
            self.tracker.emit(entity.cell, &packet);
        }
        if !(self.config.pvp && self.level.rules.pvp) {
            return;
        }
        for other in self.players_near(area) {
            let player = &self.players[other];
            if other == pid || player.entity == target || player.flying {
                continue;
            }
            let Some(push) = lift(player.pos, self.steadiness(player)) else { continue };
            let player = &mut self.players[other];
            let old = player.impulse.unwrap_or_default();
            player.impulse = Some(std::array::from_fn(|i| old[i] + push[i]));
        }
    }

    /// Netherite armor makes it harder to push someone.
    pub fn steadiness(&self, player: &Player) -> f64 {
        let armor = player.items[ARMOR..ARMOR + 4].iter();
        let heavy =
            armor.filter(|i| !i.is_empty() && self.data.item(i.id).short_name().starts_with("netherite")).count();
        heavy as f64 * 0.1
    }

    /// Living players whose body touches this area.
    pub fn players_near(&self, area: Aabb) -> Vec<Pid> {
        let (low, high) =
            (ChunkPos::at(area.min[0] - 1.0, area.min[2] - 1.0), ChunkPos::at(area.max[0] + 1.0, area.max[2] + 1.0));
        let mut out = Vec::new();
        for z in low.z..=high.z {
            for x in low.x..=high.x {
                let here = self.tracker.players(ChunkPos::new(x, z)).iter().copied();
                out.extend(
                    here.filter(|pid| self.players.get(*pid).is_some_and(|p| p.present() && p.body().touches(&area))),
                );
            }
        }
        out
    }

    /// Pushes a player in a horizontal direction. It is sent at the end of the tick.
    pub fn push(&mut self, pid: Pid, direction: [f64; 2], strength: f64) {
        let Some(player) = self.players.get(pid) else { return };
        let strength = strength * (1.0 - self.steadiness(player));
        let player = &mut self.players[pid];
        let length = direction[0].hypot(direction[1]);
        if strength <= 0.0 || length < 1e-6 {
            return;
        }
        let old = player.impulse.unwrap_or([0.0; 3]);
        let rise = if player.ground { (old[1] / 2.0 + strength).min(0.4) } else { old[1] };
        player.impulse = Some([
            old[0] / 2.0 + direction[0] / length * strength,
            rise,
            old[2] / 2.0 + direction[1] / length * strength,
        ]);
    }

    // ---- Damage ----------------------------------------------------------------------

    pub fn damage_type(&self, kind: &str) -> i32 {
        self.data.registry_id("minecraft:damage_type", &format!("minecraft:{kind}")).unwrap_or(0)
    }

    /// Does the shield block an attack from this direction?
    pub fn shielded(&self, pid: Pid, from: [f64; 3]) -> bool {
        let player = &self.players[pid];
        let Some((since, _)) = player.blocking else { return false };
        if self.world.tick < since + 5 {
            return false;
        }
        let yaw = f64::from(player.yaw).to_radians();
        let (dx, dz) = (from[0] - player.pos[0], from[2] - player.pos[2]);
        dx * -yaw.sin() + dz * yaw.cos() > 0.0
    }

    /// Deals damage. `false` if it had no effect.
    pub fn hurt(&mut self, pid: Pid, kind: &str, amount: f32, attacker: Option<Pid>) -> bool {
        self.hurt_by(pid, kind, amount, attacker, None)
    }

    /// Like [`Self::hurt`], `foe` is an attacker that is not a player.
    pub fn hurt_by(&mut self, pid: Pid, kind: &str, amount: f32, attacker: Option<Pid>, foe: Option<Foe>) -> bool {
        let tick = self.world.tick;
        let Some(player) = self.players.get(pid) else { return false };
        // Even creative mode does not escape the void and the /kill command.
        let absolute = kind == "generic_kill" || kind == "out_of_world" && player.mode != GameMode::Spectator;
        if !player.alive() || !(absolute || player.mode.mortal()) || amount.is_nan() || amount <= 0.0 {
            return false;
        }
        if attacker.is_some_and(|attacker| !self.may_harm(attacker, pid)) {
            return false;
        }
        let id = self.damage_type(kind);
        let is = |tag: &str| self.data.tag("minecraft:damage_type", &format!("minecraft:{tag}")).contains(&id);
        let (piercing, fire) = (is("bypasses_armor"), is("is_fire"));
        let (blast, fall, shot) = (is("is_explosion"), is("is_fall"), is("is_projectile"));
        if fire && player.effects.level("fire_resistance") > 0 {
            return false;
        }
        if is("burn_from_stepping") && player.enchantment(&player.items[ARMOR + 3], "frost_walker") > 0 {
            return false;
        }
        let recent = tick < player.last_hurt + PROTECTED;
        if recent && amount <= player.last_damage && !absolute {
            return false;
        }
        let source = attacker.and_then(|a| self.players.get(a)).map(|a| (a.pos, a.entity, Some(a.name().to_owned())));
        let source = source.or(foe.map(|foe| (foe.pos, foe.id, None)));
        if let Some((from, ..)) = source
            && !is("bypasses_shield")
            && self.shielded(pid, from)
        {
            let (at, pitch) = (self.players[pid].pos, 0.8 + self.rng.f32() * 0.4);
            self.sound("item.shield.block", sound::PLAYERS, at, 1.0, pitch);
            let offhand = self.players[pid].blocking.is_some_and(|(_, offhand)| offhand);
            if amount >= 3.0 {
                self.wear_hand(pid, offhand, 1 + amount as i32);
            }
            self.count(pid, Criterion::Custom("damage_blocked_by_shield"), (amount * 10.0).round() as i32);
            return false;
        }

        self.world.vibrate(self.players[pid].pos, frequency::DAMAGE, true);
        let resistible = !absolute && !is("bypasses_effects") && !is("bypasses_resistance");
        let enchanted = !absolute && !is("bypasses_effects") && !is("bypasses_enchantments");
        let breach = if is("is_player_attack") { self.breach(attacker) } else { 0.0 };
        let steady = is("no_knockback");
        let player = &mut self.players[pid];
        let mut damage = if recent { amount - player.last_damage } else { amount };
        if !piercing {
            let (armor, toughness) = player.armor_points(self.data);
            let effective = (armor - damage / (2.0 + toughness / 4.0)).clamp(armor * 0.2, 20.0);
            let wear = (damage / 4.0).max(1.0) as i32;
            damage *= 1.0 - (effective / 25.0 - breach).clamp(0.0, 1.0);
            for slot in ARMOR..ARMOR + 4 {
                let unbreaking = player.enchantment(&player.items[slot], "unbreaking").max(0) as f32;
                // Armor benefits less from unbreaking than tools.
                let chance = 0.6 + 0.4 / (unbreaking + 1.0);
                let wear = (0..wear).filter(|_| self.rng.f32() < chance).count() as i32;
                if player.items[slot].wear(self.data, wear)
                    && let Some(cell) = player.cell
                {
                    // 49 head, 50 chest, 51 legs, 52 feet
                    let event = 49 + (slot - ARMOR) as u8;
                    self.tracker.emit(cell, &packets::entity_event(player.entity, event));
                }
            }
        }
        let mut resisted = 0.0;
        if resistible {
            let full = damage;
            damage *= (5 - player.effects.level("resistance").min(5)) as f32 / 5.0;
            resisted = full - damage;
        }
        if enchanted {
            let guard: i32 = player.items[ARMOR..ARMOR + 4]
                .iter()
                .map(|item| {
                    player.enchantment(item, "protection")
                        + if fall { 3 * player.enchantment(item, "feather_falling") } else { 0 }
                        + if fire { 2 * player.enchantment(item, "fire_protection") } else { 0 }
                        + if blast { 2 * player.enchantment(item, "blast_protection") } else { 0 }
                        + if shot { 2 * player.enchantment(item, "projectile_protection") } else { 0 }
                })
                .sum();
            damage *= 1.0 - guard.clamp(0, 20) as f32 / 25.0;
        }

        player.last_damage = amount;
        player.exhaust(self.data.damage.get(id as usize).map_or(0.0, |(_, exhaustion)| *exhaustion));
        if let Some((_, id, name)) = &source {
            player.attacker = Some((*id, tick));
            if let Some(name) = name {
                player.last_attacker = Some((name.clone(), tick));
            }
        }
        // Extra hearts absorb the damage first.
        let soaked = damage.min(player.absorption);
        player.absorption -= soaked;
        player.health = (player.health - (damage - soaked)).max(0.0);
        let (entity, pos, yaw) = (player.entity, player.pos, player.yaw);
        let fatal = player.health <= 0.0;
        if self.board.counting {
            let losses =
                [("damage_taken", damage - soaked), ("damage_absorbed", soaked), ("damage_resisted", resisted)];
            for (statistic, loss) in losses {
                self.count(pid, Criterion::Custom(statistic), (loss * 10.0).round() as i32);
            }
        }
        let player = &mut self.players[pid];
        if !recent {
            player.last_hurt = tick;
            let direction = source.as_ref().map(|(from, ..)| [pos[0] - from[0], pos[2] - from[2]]);
            let angle = direction.map_or(0.0, |[x, z]| (-z).atan2(-x).to_degrees() as f32 - yaw);
            player.out.send(packets::hurt_animation(entity, angle));
            if let Some(cell) = player.cell {
                let cause = source.as_ref().map(|(_, entity, _)| *entity);
                self.tracker.emit(cell, &packets::damage(entity, id, cause));
            }
            if let Some(direction) = direction.filter(|_| !steady) {
                self.push(pid, direction, 0.4);
            }
        }
        if let Some((_, enemy, _)) = &source
            && PRICKED.contains(&kind)
        {
            self.prick(pid, *enemy);
        }
        // Not even a totem helps against the void.
        if fatal
            && (self.data.tag("minecraft:damage_type", "minecraft:bypasses_invulnerability").contains(&id)
                || !self.defy_death(pid))
        {
            self.die(pid, kind, attacker, foe);
        } else if self.players[pid].sleeping.is_some() {
            self.wake(pid);
        }
        if let Some((_, enemy, _)) = source {
            self.rally(pid, enemy);
        }
        true
    }

    /// Every piece of armor with thorns may hurt the attacker, which wears it down.
    fn prick(&mut self, pid: Pid, enemy: i32) {
        let player = &mut self.players[pid];
        for slot in ARMOR..ARMOR + 4 {
            let thorns = player.enchantment(&player.items[slot], "thorns");
            if thorns <= 0 || self.rng.f32() >= 0.15 * thorns as f32 {
                continue;
            }
            // The attacker may be in the middle of its own turn, so it only feels this afterwards.
            self.stings.push((enemy, player.entity, 1.0 + self.rng.f32() * 4.0));
            let unbreaking = player.enchantment(&player.items[slot], "unbreaking").max(0) as f32;
            let chance = 0.6 + 0.4 / (unbreaking + 1.0);
            let wear = (0..2).filter(|_| self.rng.f32() < chance).count() as i32;
            if player.items[slot].wear(self.data, wear)
                && let Some(cell) = player.cell
            {
                self.tracker.emit(cell, &packets::entity_event(player.entity, 49 + (slot - ARMOR) as u8));
            }
        }
    }

    /// Lets the thorns of this tick prick.
    pub fn settle_stings(&mut self) {
        for (enemy, wearer, harm) in std::mem::take(&mut self.stings) {
            if let Some(pid) = self.players.by_entity(enemy) {
                self.hurt(pid, "thorns", harm, self.players.by_entity(wearer));
            } else if let Some(index) = self.entities.by_id(enemy) {
                self.hurt_mob(index, "thorns", harm, Some(wearer));
            }
        }
    }

    fn death_message(&self, pid: Pid, kind: &str, attacker: Option<Pid>, foe: Option<Foe>) -> Text {
        let player = &self.players[pid];
        let name = |name: &str| self.styled_name(name);
        if kind == "bad_respawn_point" {
            let link = Text::translate("death.attack.badRespawnPoint.link", Vec::new());
            let link = Text::new("[").push(link).push(Text::new("]"));
            return Text::translate("death.attack.badRespawnPoint.message", vec![name(player.name()), link]);
        }
        let id = self.data.damage.get(self.damage_type(kind) as usize).map_or("generic", |(message, _)| message);
        if let Some(killer) = attacker.and_then(|a| self.players.get(a)) {
            return Text::translate(&format!("death.attack.{id}"), vec![name(player.name()), name(killer.name())]);
        }
        if let Some(foe) = foe {
            let foe = Text::translate(&format!("entity.minecraft.{}", foe.name), Vec::new());
            return Text::translate(&format!("death.attack.{id}"), vec![name(player.name()), foe]);
        }
        // Without a direct cause, whoever attacked shortly before counts.
        let blamed = player.last_attacker.as_ref().filter(|(_, at)| self.world.tick < at + BLAME);
        match blamed.filter(|(other, _)| other != player.name()) {
            Some((other, _)) => {
                Text::translate(&format!("death.attack.{id}.player"), vec![name(player.name()), name(other)])
            }
            None => {
                let id = id.strip_suffix(".player").unwrap_or(id);
                Text::translate(&format!("death.attack.{id}"), vec![name(player.name())])
            }
        }
    }

    fn die(&mut self, pid: Pid, kind: &str, attacker: Option<Pid>, foe: Option<Foe>) {
        let message = self.death_message(pid, kind, attacker, foe);
        self.world.vibrate(self.players[pid].pos, frequency::DIE, true);
        let player = &mut self.players[pid];
        player.dead = Some(self.world.tick);
        player.health = 0.0;
        (player.fire, player.fall, player.impulse) = (0, 0.0, None);
        player.soar = Soar::default();
        (player.effects, player.absorption) = (Effects::default(), 0.0);
        self.wake(pid);
        self.unseat(pid);
        self.stop_digging(pid);
        self.stop_consuming(pid);
        self.close_window(pid, true);
        self.with_plugins(|plugin, server| plugin.on_death(server, pid, attacker));
        if self.players.get(pid).is_none() {
            return;
        }
        if !self.level.rules.keep_inventory {
            self.drop_belongings(pid, attacker);
        }
        let player = &mut self.players[pid];
        let entity = player.entity;
        let shown = if self.level.rules.show_death_messages { message.clone() } else { Text::default() };
        player.out.send(packets::combat_kill(entity, &shown));
        let metadata = player.metadata();
        if let Some(cell) = player.cell {
            self.tracker.emit(cell, &packets::entity_event(entity, 3));
        }
        self.tracker.emit_from(&mut self.players, pid, &metadata);
        let registry = "minecraft:entity_type";
        let human = self.ids.player;
        let cause = match foe {
            _ if attacker.is_some() => Some(human),
            Some(foe) => self.data.registry_id(registry, &format!("minecraft:{}", rc_data::short(foe.name))),
            None => None,
        };
        self.count_death(pid, cause);
        if let Some(killer) = attacker.filter(|killer| *killer != pid) {
            let name = self.players[pid].name().to_owned();
            self.count_kill(killer, &name, true, human);
        }
        let killer = attacker.and_then(|a| self.players.get(a)).map(|a| a.name().to_owned());
        let blamed = killer.or(foe.map(|foe| foe.name.to_owned())).map(|name| format!(", opponent: {name}"));
        info!("{} died ({kind}{})", self.players[pid].name(), blamed.unwrap_or_default());
        if self.level.rules.show_death_messages {
            // Every client builds the finished sentence in its own language.
            self.announce_death(pid, &message);
        }
    }

    /// Scatters the inventory. Part of the experience goes to the opponent.
    fn drop_belongings(&mut self, pid: Pid, attacker: Option<Pid>) {
        let player = &mut self.players[pid];
        let [x, y, z] = player.pos;
        let items: Vec<ItemStack> = player.items[ARMOR..=OFFHAND].iter_mut().map(std::mem::take).collect();
        let bounty = (player.xp_level * 7).min(100);
        (player.xp_level, player.xp_progress, player.xp_total) = (0, 0.0, 0);
        player.out.send(packets::experience(0.0, 0, 0));
        for item in items.into_iter().filter(|i| !i.is_empty()) {
            if item.enchantments().iter().any(|(name, _)| *name == "minecraft:vanishing_curse") {
                continue;
            }
            let (speed, angle) = (self.rng.f64() * 0.5, self.rng.f64() * std::f64::consts::TAU);
            let velocity = [-angle.sin() * speed, 0.2, angle.cos() * speed];
            self.spawn(Kind::Item { stack: item, delay: 40 }, [x, y + 1.32, z], velocity);
        }
        if let Some(killer) = attacker.filter(|a| self.players.get(*a).is_some()) {
            self.give_experience(killer, bounty);
        }
    }

    /// Where a player returns to: dimension, position and whether their own place is gone. `None` while
    /// it is still being loaded. With `spare`, an anchor keeps its charge.
    pub fn homecoming(&mut self, pid: Pid, spare: bool) -> Option<(Dim, [f64; 3], bool)> {
        let player = &self.players[pid];
        let (bed, dim) = (player.respawn.filter(|_| self.has_dim(player.respawn_dim)), player.respawn_dim);
        if let Some(bed) = bed {
            if !self.visit(dim, |server| server.world.gather(bed, 2)) {
                return None;
            }
            if let Some(pos) = self.visit(dim, |server| server.revival(bed, spare)) {
                return Some((dim, pos, false));
            }
        }
        let pos = self.visit(Dim::Overworld, |server| server.spawn_position(None));
        Some((Dim::Overworld, pos, bed.is_some()))
    }

    pub fn respawn(&mut self, pid: Pid) {
        let player = &self.players[pid];
        if player.alive() {
            return;
        }
        let (from, credits) = (player.dim, player.credits);
        let Some((home, pos, lost)) = self.homecoming(pid, credits) else {
            self.players[pid].reviving = true;
            return;
        };
        self.players[pid].reviving = false;
        if credits {
            // Nobody died, the way out of the End led here.
            let player = &mut self.players[pid];
            (player.dead, player.credits) = (None, false);
            self.journey(pid, home, pos, self.level.spawn_yaw, 0.0);
            return;
        }
        let yaw = self.level.spawn_yaw;
        let hardcore = self.level.hardcore;
        let player = &mut self.players[pid];
        player.dead = None;
        (player.health, player.food, player.saturation, player.exhaustion) = (MAX_HEALTH, 20, 5.0, 0.0);
        (player.air, player.fire, player.fall, player.food_timer) = (crate::player::MAX_AIR, 0, 0.0, 0);
        (player.last_hurt, player.last_attacker, player.sprinting) = (0, None, false);
        player.attacker = None;
        if hardcore {
            player.mode = GameMode::Spectator;
            player.flying = true;
        }
        if lost {
            player.respawn = None;
            player.message(Text::translate("block.minecraft.spawn.not_valid", Vec::new()));
        }
        if home == from {
            self.send_respawn(pid, false);
            self.teleport(pid, pos, yaw, 0.0);
            let abilities = self.players[pid].abilities();
            self.players[pid].out.send(abilities);
            self.refresh_player(pid);
        } else {
            self.journey(pid, home, pos, yaw, 0.0);
        }
        if hardcore {
            let mut packet = packets::info_update(4, 1);
            rc_protocol::Write::uuid(&mut packet, self.players[pid].profile.id);
            rc_protocol::Write::varint(&mut packet, GameMode::Spectator as i32);
            self.broadcast(&packet);
        }
    }

    // ---- Experience ------------------------------------------------------------------

    /// Experience someone earned. Mending uses it up first.
    pub fn give_experience(&mut self, pid: Pid, amount: i32) {
        let rest = self.mend(pid, amount);
        self.add_experience(pid, rest);
    }

    /// Repairs worn or held items with mending and returns the experience that is left.
    fn mend(&mut self, pid: Pid, mut amount: i32) -> i32 {
        let Some(player) = self.players.get_mut(pid) else { return 0 };
        let slots = [crate::inventory::HOTBAR + player.held, OFFHAND].into_iter().chain(ARMOR..ARMOR + 4);
        let mut worn: Vec<usize> = slots
            .filter(|slot| player.items[*slot].damage() > 0 && level_of(&player.items[*slot], "mending") > 0)
            .collect();
        while amount > 0 && !worn.is_empty() {
            let slot = worn.swap_remove(self.rng.below(worn.len() as u32) as usize);
            let damage = player.items[slot].damage();
            let fixed = damage.min(amount.saturating_mul(2));
            player.items[slot].set_damage(damage - fixed);
            amount -= fixed / 2;
        }
        amount
    }

    pub fn add_experience(&mut self, pid: Pid, amount: i32) {
        let Some(player) = self.players.get_mut(pid) else { return };
        if amount <= 0 {
            return;
        }
        player.xp_total = player.xp_total.saturating_add(amount);
        let mut points = player.xp_progress * level_cost(player.xp_level) as f32 + amount as f32;
        while points >= level_cost(player.xp_level) as f32 {
            points -= level_cost(player.xp_level) as f32;
            player.xp_level += 1;
        }
        player.xp_progress = points / level_cost(player.xp_level) as f32;
        let packet = packets::experience(player.xp_progress, player.xp_level, player.xp_total);
        player.out.send(packet);
        let (pos, pitch) = (player.pos, 0.55 + self.rng.f32() * 0.7);
        self.sound("entity.experience_orb.pickup", sound::PLAYERS, pos, 0.1, pitch);
    }

    // ---- Explosions ------------------------------------------------------------------

    /// Blasts away blocks and injures everything nearby.
    pub fn explode(&mut self, center: [f64; 3], power: f32, owner: Option<String>) {
        self.blast(center, power, owner.map_or(Blame::Nobody, Blame::Player), true, false);
    }

    /// Like [`Self::explode`]. Without `breaks` all blocks stay intact, with `fire` some of it burns afterwards.
    pub fn blast(&mut self, center: [f64; 3], power: f32, blame: Blame, breaks: bool, fire: bool) {
        let (owner, foe) = match &blame {
            Blame::Player(name) => (Some(name.clone()), None),
            Blame::Mob(foe) => (None, Some(*foe)),
            Blame::Nobody | Blame::Place => (None, None),
        };
        let kind = match blame {
            Blame::Nobody => "explosion",
            Blame::Player(_) | Blame::Mob(_) => "player_explosion",
            Blame::Place => "bad_respawn_point",
        };
        self.world.vibrate(center, frequency::DIE, owner.is_some());
        let mut blocks = if breaks || fire { self.blast_area(center, power) } else { Vec::new() };
        // Random order, so that the loot is spread evenly.
        for i in (1..blocks.len()).rev() {
            blocks.swap(i, self.rng.below(i as u32 + 1) as usize);
        }
        self.hit_by_blast(center, power, (owner.as_deref(), foe, kind), None);
        for pos in blocks.iter().copied().filter(|_| breaks) {
            let state = self.world.block(pos);
            if self.data.block(state).short_name() == "tnt" {
                self.world.place(pos, 0);
                let fuse = 10 + self.rng.below(20) as i32;
                self.ignite_tnt(pos, fuse, owner.clone());
                continue;
            }
            self.world.drop_loot(pos, state, &ItemStack::EMPTY, &mut self.rng);
            self.world.spill(pos);
            self.world.place(pos, 0);
        }
        for pos in blocks.into_iter().filter(|_| fire) {
            let ground = self.world.block(pos.offset(0, -1, 0));
            if self.data.has(ground, state_flags::FULL_OPAQUE) && self.rng.below(3) == 0 {
                self.world.kindle(&self.tables, pos);
            }
        }
    }

    /// Follows rays outward from the center until their power is used up.
    pub fn blast_area(&mut self, center: [f64; 3], power: f32) -> Vec<BlockPos> {
        const EDGE: i32 = 16;
        let mut found = FxHashSet::default();
        for i in 0..EDGE * EDGE * EDGE {
            let (x, y, z) = (i % EDGE, i / EDGE % EDGE, i / EDGE / EDGE);
            if ![x, y, z].iter().any(|v| *v == 0 || *v == EDGE - 1) {
                continue;
            }
            let ray = [x, y, z].map(|v| f64::from(v) / f64::from(EDGE - 1) * 2.0 - 1.0);
            let length = ray.iter().map(|v| v * v).sum::<f64>().sqrt();
            let ray = ray.map(|v| v / length * 0.3);
            let mut force = power * (0.7 + self.rng.f32() * 0.6);
            let mut at = center;
            while force > 0.0 {
                let pos = BlockPos::new(at[0].floor() as i32, at[1].floor() as i32, at[2].floor() as i32);
                let Some(state) = self.world.get(pos) else { break };
                if !self.data.is_air(state) {
                    let resistance = if self.data.fluid[usize::from(state)] != 0 {
                        100.0
                    } else {
                        self.data.block(state).resistance
                    };
                    force -= (resistance + 0.3) * 0.3;
                    if force > 0.0 {
                        found.insert(pos);
                    }
                }
                at = std::array::from_fn(|i| at[i] + ray[i]);
                force -= 0.225;
            }
        }
        let mut blocks: Vec<BlockPos> = found.into_iter().collect();
        blocks.sort_unstable_by_key(|p| (p.y, p.z, p.x));
        blocks
    }

    /// Fraction of the body that is freely visible from the center.
    fn exposure(&self, center: [f64; 3], body: Aabb) -> f64 {
        let size: [f64; 3] = std::array::from_fn(|a| body.max[a] - body.min[a]);
        let step = size.map(|s| 1.0 / (s * 2.0 + 1.0));
        let count = step.map(|s| (1.0 / s).floor() as i32);
        // The grid is centered, except for the height.
        let start = [0, 1, 2].map(|a| {
            let margin = (1.0 - f64::from(count[a]) * step[a]) / 2.0;
            body.min[a] + if a == 1 { 0.0 } else { margin }
        });
        let (mut open, mut total) = (0, 0);
        for (x, y, z) in
            (0..=count[0]).flat_map(|x| (0..=count[1]).flat_map(move |y| (0..=count[2]).map(move |z| (x, y, z))))
        {
            let share = [x, y, z].map(f64::from);
            // Seen from the body, so that the ground it stands on does not cover it.
            let point: [f64; 3] = std::array::from_fn(|a| start[a] + size[a] * share[a] * step[a]);
            let delta: [f64; 3] = std::array::from_fn(|a| center[a] - point[a]);
            let distance = delta.iter().map(|d| d * d).sum::<f64>().sqrt();
            total += 1;
            let blocked = distance > 1e-6
                && self.world.raycast(point, delta.map(|d| d / distance), distance, Aim::Solid).is_some();
            open += i32::from(!blocked);
        }
        f64::from(open) / f64::from(total)
    }

    /// A gust of wind: it pushes everyone away but hurts nobody.
    pub fn blow(&mut self, center: [f64; 3], power: f32, force: f64) {
        self.hit_by_blast(center, power, (None, None, "explosion"), Some(force));
    }

    fn hit_by_blast(
        &mut self,
        center: [f64; 3],
        power: f32,
        (owner, foe, kind): (Option<&str>, Option<Foe>, &str),
        wind: Option<f64>,
    ) {
        let force = wind.unwrap_or(1.0);
        let reach = f64::from(power) * 2.0;
        let impact = |body: Aabb, pos: [f64; 3], server: &Self| -> f64 {
            let distance = (0..3).map(|i| (pos[i] - center[i]).powi(2)).sum::<f64>().sqrt() / reach;
            if distance > 1.0 { 0.0 } else { (1.0 - distance) * server.exposure(center, body) }
        };
        let damage = |impact: f64| ((impact * impact + impact) / 2.0 * 7.0 * reach + 1.0).floor() as f32;
        let area = Aabb { min: center.map(|v| v - reach - 1.0), max: center.map(|v| v + reach + 1.0) };
        let blame = owner.and_then(|name| self.players.by_name(name));
        let cells: Vec<ChunkPos> = {
            let (low, high) = (ChunkPos::at(area.min[0], area.min[2]), ChunkPos::at(area.max[0], area.max[2]));
            (low.z..=high.z).flat_map(|z| (low.x..=high.x).map(move |x| ChunkPos::new(x, z))).collect()
        };
        for index in cells.iter().flat_map(|c| self.tracker.entities(*c).to_vec()).collect::<Vec<_>>() {
            let Some(entity) = self.entities.get(index).filter(|e| e.body().touches(&area)) else { continue };
            let strength = impact(entity.body(), entity.pos, self);
            if strength <= 0.0 {
                continue;
            }
            if matches!(entity.kind, Kind::Item { .. }) && wind.is_none() {
                if damage(strength) >= 5.0 {
                    let entity = entity.clone();
                    self.remove_entity(index);
                    self.unpack_item(&entity);
                }
                continue;
            }
            if matches!(entity.kind, Kind::Prop(_)) {
                if wind.is_none() {
                    self.hit_prop(index, blame, damage(strength), true);
                }
                continue;
            }
            if matches!(entity.kind, Kind::Mob(_)) && wind.is_none() {
                let source = blame.map(|pid| self.players[pid].entity).or(foe.map(|foe| foe.id));
                let mut harm = damage(strength);
                if let Kind::Mob(mob) = &entity.kind
                    && let Some(drake) = mob.drake()
                {
                    // Every part of the dragon feels the explosion on its own.
                    let boxes = drake.boxes(entity.pos).into_iter().enumerate();
                    let parts = boxes.map(|(part, body)| {
                        let foot = [(body.min[0] + body.max[0]) / 2.0, body.min[1], (body.min[2] + body.max[2]) / 2.0];
                        let strength = impact(body, foot, self);
                        if strength > 0.0 { softened(damage(strength), part < 2) } else { 0.0 }
                    });
                    harm = parts.fold(0.0, f32::max);
                }
                self.hurt_mob(index, "explosion", harm, source);
            }
            if let Some(entity) = self.entities.get_mut(index) {
                let away: [f64; 3] = std::array::from_fn(|i| entity.pos[i] - center[i]);
                let length = away.iter().map(|v| v * v).sum::<f64>().sqrt().max(1e-6);
                (0..3).for_each(|i| entity.velocity[i] += away[i] / length * strength * force);
                entity.set_resting(false);
            }
        }
        let mut pushed: Vec<(Pid, [f64; 3])> = Vec::new();
        for pid in self.players_near(area) {
            let player = &self.players[pid];
            let strength = impact(player.body(), player.pos, self);
            if strength <= 0.0 {
                continue;
            }
            let eyes = player.eyes();
            let away: [f64; 3] = std::array::from_fn(|i| eyes[i] - center[i]);
            let length = away.iter().map(|v| v * v).sum::<f64>().sqrt().max(1e-6);
            let flying = player.flying;
            let force = force * (1.0 - 0.15 * f64::from(player.plated("blast_protection"))).max(0.0);
            // Whoever blows themselves up was not killed "by" an attacker.
            let other = blame.filter(|b| *b != pid);
            let harm = damage(strength);
            let harm = if foe.is_some() || kind == "bad_respawn_point" { self.scaled(harm) } else { harm };
            if wind.is_none() {
                self.hurt_by(pid, kind, harm, None, foe);
            }
            if let Some(name) = other.and_then(|o| self.players.get(o)).map(|p| p.name().to_owned())
                && let Some(player) = self.players.get_mut(pid)
            {
                player.last_attacker = Some((name, self.world.tick));
            }
            if !flying {
                pushed.push((pid, away.map(|v| v / length * strength * force)));
            }
        }
        let far = 64.0 * 64.0;
        let near = |p: &Player| (0..3).map(|i| (p.pos[i] - center[i]).powi(2)).sum::<f64>() < far;
        for (pid, player) in self.players.locals_mut().filter(|(_, p)| near(p)) {
            let knock = pushed.iter().find(|(p, _)| *p == pid).map(|(_, v)| *v);
            if let Some(knock) = knock {
                player.budget += 20.0 * knock.iter().map(|v| v.abs()).sum::<f64>();
            }
            player.out.send(packets::explosion(center, power, knock, wind.is_some()));
        }
    }
}

/// Additional damage of a mace after a fall: the first blocks count the most.
fn plunge(height: f64, density: i32) -> f32 {
    let bonus = 4.0 * height.min(3.0) + 2.0 * (height - 3.0).clamp(0.0, 5.0) + (height - 8.0).max(0.0);
    (bonus + 0.5 * f64::from(density) * height) as f32
}

/// Points a level needs to reach the next.
pub fn level_cost(level: i32) -> i32 {
    match level {
        30.. => 112 + (level - 30) * 9,
        15.. => 37 + (level - 15) * 5,
        _ => 7 + level * 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maces_hit_harder_from_greater_heights() {
        assert_eq!([2.0, 3.0, 8.0, 20.0].map(|height| plunge(height, 0)), [8.0, 12.0, 22.0, 34.0]);
        assert_eq!(plunge(20.0, 5), 84.0);
    }

    #[test]
    fn experience_costs_match_the_known_totals() {
        // Known sums: level 16 needs 352 points, level 30 needs 1395.
        assert_eq!((0..16).map(level_cost).sum::<i32>(), 352);
        assert_eq!((0..30).map(level_cost).sum::<i32>(), 1395);
    }
}
