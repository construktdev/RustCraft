//! Projectiles: arrows and everything players throw.
//!
//! The clients compute the trajectory themselves. The server flies the same trajectory along and
//! decides what is hit.

use rc_protocol::{BlockPos, Compound};
use rc_world::item::Potion;
use rc_world::{ChunkPos, ItemStack};

use crate::boss::Bolt;
use crate::combat::Mark;
use crate::dragon::softened;
use crate::effects::Effect;
use crate::entity::{Entity, Kind};
use crate::inventory::{HOTBAR, MAIN, OFFHAND};
use crate::motion::Aabb;
use crate::packets::{self, sound};
use crate::play::Aim;
use crate::player::{GameMode, Relay};
use crate::props::Prop;
use crate::ranged::{PRONGS, Trident};
use crate::server::Server;
use crate::tame::uuid_from;
use crate::vibrations::frequency;
use crate::world::Pid;

/// Stuck arrows disappear after this time, in ticks
const ARROW_LIFE: u32 = 1200;
/// Color of potions without an effect
const PLAIN: i32 = -13_083_194;

#[derive(Clone, Debug)]
pub struct Missile {
    /// Entity of the shooter
    pub owner: i32,
    /// ID of the entity type
    pub kind: i32,
    pub item: ItemStack,
    /// Only arrows injure and get stuck.
    pub arrow: Option<Arrow>,
    /// Skulls and fireballs fly straight ahead.
    pub bolt: Option<Bolt>,
}

#[derive(Clone, Debug, Default)]
pub struct Arrow {
    pub damage: f64,
    pub punch: i32,
    pub fire: bool,
    pub critical: bool,
    /// Whoever picks it up gets it back.
    pub keep: bool,
    /// Block it is stuck in, and since when
    pub stuck: Option<(BlockPos, u32)>,
    /// How many creatures it flies through, and which ones it already went through
    pub pierce: u8,
    pub passed: Vec<i32>,
    pub crossbow: bool,
    pub trident: Option<Trident>,
}

impl Missile {
    /// A trident that was saved with its chunk
    pub fn restore(tag: &Compound) -> Option<Self> {
        let item = ItemStack::from_nbt(tag.compound("item")?);
        let kind = rc_data::data().registry_id("minecraft:entity_type", "minecraft:trident")?;
        let trident = Trident {
            owner: uuid_from(tag.get("Owner"))?,
            loyalty: level_of(&item, "loyalty").clamp(0, 127) as u8,
            spent: tag.int("DealtDamage").unwrap_or(0) != 0,
            returning: false,
        };
        let keep = tag.int("pickup").unwrap_or(1) == 1;
        let arrow = Arrow { damage: PRONGS, keep, trident: Some(trident), ..Arrow::default() };
        (!item.is_empty()).then_some(Self { owner: -1, kind, item, arrow: Some(arrow), bolt: None })
    }
}

/// Level of an enchantment on an item
pub fn level_of(item: &ItemStack, name: &str) -> i32 {
    item.enchantments().iter().find(|(n, _)| rc_data::short(n) == name).map_or(0, |(_, level)| *level)
}

impl Missile {
    fn gravity(&self, name: &str) -> f64 {
        match name {
            _ if self.arrow.is_some() => 0.05,
            "splash_potion" | "lingering_potion" => 0.05,
            "experience_bottle" => 0.07,
            _ => 0.03,
        }
    }
}

/// Angles of a flying projectile.
pub fn heading(velocity: [f64; 3]) -> (f32, f32) {
    let [x, y, z] = velocity;
    (x.atan2(z).to_degrees() as f32, y.atan2(x.hypot(z)).to_degrees() as f32)
}

/// Lets an arrow fly on through its victim. `false` if it does not get through.
fn pierce(entity: &mut Entity, victim: i32) -> bool {
    let Kind::Missile(missile) = &mut entity.kind else { return false };
    let Some(arrow) = missile.arrow.as_mut().filter(|arrow| arrow.pierce > 0) else { return false };
    arrow.passed.push(victim);
    arrow.passed.len() <= usize::from(arrow.pierce)
}

/// Average color of all effects, stronger ones count more.
pub fn blend(potion: &Potion) -> i32 {
    if let Some(color) = potion.color {
        return color;
    }
    let kinds = &rc_data::data().effects;
    let (mut sum, mut weight) = ([0; 3], 0);
    for (id, _, level) in &potion.doses {
        let Some(kind) = kinds.get(*id as usize) else { continue };
        let share = i32::from(*level) + 1;
        for (part, shift) in sum.iter_mut().zip([16, 8, 0]) {
            *part += (kind.color >> shift & 0xFF) * share;
        }
        weight += share;
    }
    if weight == 0 { PLAIN } else { sum.iter().fold(0xFF, |color, part| (color << 8) | (part / weight)) }
}

impl Server {
    /// Throws the item in the hand. `false` if it cannot be thrown.
    pub fn throw_item(&mut self, pid: Pid, offhand: bool, name: &str) -> bool {
        let (kind, speed, lift) = match name {
            "snowball" => ("snowball", 1.5, 0.0),
            "egg" | "blue_egg" | "brown_egg" => ("egg", 1.5, 0.0),
            "ender_pearl" => ("ender_pearl", 1.5, 0.0),
            "wind_charge" => ("wind_charge", 1.5, 0.0),
            "splash_potion" => ("splash_potion", 0.5, -20.0),
            "lingering_potion" => ("lingering_potion", 0.5, -20.0),
            "experience_bottle" => ("experience_bottle", 0.7, -20.0),
            _ => return false,
        };
        let item = self.players[pid].hand(offhand).with_count(1);
        let (pos, pitch) = (self.players[pid].pos, 0.4 / (self.rng.f32() * 0.4 + 0.8));
        self.sound(&format!("entity.{kind}.throw"), sound::PLAYERS, pos, 0.5, pitch);
        let bolt = (name == "wind_charge").then_some(Bolt::Gust);
        self.launch(pid, kind, item, (speed, lift), None, bolt);
        self.consume(pid, offhand);
        true
    }

    /// Slot of the arrow a bow shoots next. Crossbows also shoot rockets held in a hand.
    pub fn ammunition(&self, pid: Pid, rockets: bool) -> Option<usize> {
        let player = &self.players[pid];
        let held = HOTBAR + player.held;
        let rocket = |slot: &usize| {
            let item = &player.items[*slot];
            !item.is_empty() && self.data.item(item.id).short_name() == "firework_rocket"
        };
        let slots = [OFFHAND, held].into_iter().chain(HOTBAR..HOTBAR + 9).chain(MAIN..HOTBAR);
        let fits = |slot: &usize| {
            let item = &player.items[*slot];
            !item.is_empty() && self.data.item(item.id).short_name().ends_with("arrow")
        };
        let hands = [OFFHAND, held].into_iter().filter(|_| rockets).find(|slot| fits(slot) || rocket(slot));
        hands.or_else(|| slots.into_iter().find(fits))
    }

    /// Releases the drawn bowstring.
    pub fn release_bow(&mut self, pid: Pid) {
        let Some((since, offhand)) = self.players[pid].drawing else { return };
        let bow = self.players[pid].hand(offhand).clone();
        if self.data.item(bow.id).short_name() != "bow" {
            return;
        }
        let drawn = (self.world.tick - since) as f64 / 20.0;
        let power = ((drawn * drawn + drawn * 2.0) / 3.0).min(1.0);
        let creative = self.players[pid].mode == GameMode::Creative;
        let slot = self.ammunition(pid, false);
        if power < 0.1 || slot.is_none() && !creative {
            return;
        }
        let plain = self.data.item_id("arrow").unwrap_or(0);
        let item = slot.map_or(ItemStack::new(plain, 1), |slot| self.players[pid].items[slot].with_count(1));
        let level = |name: &str| self.players[pid].enchantment(&bow, name);
        let strength = level("power");
        let free = creative || level("infinity") > 0 && item.id == plain;
        let arrow = Arrow {
            damage: 2.0 + if strength > 0 { 0.5 * f64::from(strength) + 0.5 } else { 0.0 },
            punch: level("punch"),
            fire: level("flame") > 0,
            critical: power >= 1.0,
            keep: !free,
            ..Arrow::default()
        };
        let kind = if self.data.item(item.id).short_name() == "spectral_arrow" { "spectral_arrow" } else { "arrow" };
        self.launch(pid, kind, item, (power * 3.0, 0.0), Some(arrow), None);
        if !free && let Some(slot) = slot {
            self.players[pid].items[slot].split(1);
        }
        self.wear_hand(pid, offhand, 1);
        let (pos, pitch) = (self.players[pid].pos, 1.0 / (self.rng.f32() * 0.4 + 1.2) + power as f32 * 0.5);
        self.sound("entity.arrow.shoot", sound::PLAYERS, pos, 1.0, pitch);
    }

    pub fn launch(
        &mut self,
        pid: Pid,
        kind: &str,
        item: ItemStack,
        (speed, lift): (f64, f32),
        arrow: Option<Arrow>,
        bolt: Option<Bolt>,
    ) {
        let Some(kind) = self.data.registry_id("minecraft:entity_type", &format!("minecraft:{kind}")) else { return };
        let player = &self.players[pid];
        let (yaw, pitch) = (f64::from(player.yaw).to_radians(), f64::from(player.pitch).to_radians());
        let raised = f64::from(player.pitch + lift).to_radians();
        let aim = [-yaw.sin() * pitch.cos(), -raised.sin(), yaw.cos() * pitch.cos()];
        let length = aim.iter().map(|v| v * v).sum::<f64>().sqrt().max(1e-6);
        // The momentum of the thrower is added.
        let own: [f64; 3] = std::array::from_fn(|i| (player.pos[i] - player.before[i]).clamp(-1.0, 1.0));
        let own = [own[0], if player.ground { 0.0 } else { own[1] }, own[2]];
        let ([x, y, z], owner) = (player.eyes(), player.entity);
        let velocity = std::array::from_fn(|i| {
            let spread = 0.017_227_5 * (self.rng.f64() - self.rng.f64());
            (aim[i] / length + spread) * speed + own[i]
        });
        let drop = if bolt.is_some() { 0.0 } else { 0.1 };
        self.spawn(Kind::Missile(Box::new(Missile { owner, kind, item, arrow, bolt })), [x, y - drop, z], velocity);
    }

    /// Moves a projectile. `false` if it disappears.
    pub fn tick_missile(&mut self, index: usize, entity: &mut Entity) -> bool {
        let Kind::Missile(missile) = &mut entity.kind else { return false };
        match missile.bolt {
            Some(Bolt::Rocket { .. }) => return self.tick_rocket(index, entity),
            Some(Bolt::Float(_)) => return self.tick_float(index, entity),
            Some(Bolt::Eye { goal, lasting }) => return self.tick_eye(index, entity, goal, lasting),
            Some(Bolt::Seeker(seeker)) => return self.tick_seeker(index, entity, seeker),
            Some(bolt) => return self.tick_bolt(index, entity, bolt),
            None => {}
        }
        if missile.arrow.as_ref().is_some_and(|arrow| arrow.trident.is_some())
            && let Some(keep) = self.recall(index, entity)
        {
            return keep;
        }
        let Kind::Missile(missile) = &mut entity.kind else { return false };
        if let Some(arrow) = &mut missile.arrow
            && let Some((block, since)) = arrow.stuck
        {
            let loyal = arrow.keep && arrow.trident.is_some_and(|trident| trident.loyalty > 0);
            if entity.age > since + ARROW_LIFE && !loyal {
                return false;
            }
            if self.world.get(block).is_none_or(|state| !self.data.collision(state).is_empty()) {
                return true;
            }
            // The support is gone, it keeps falling.
            arrow.stuck = None;
            entity.velocity = [0.0, -0.05, 0.0];
            entity.set_resting(false);
            let meta = entity.metadata();
            self.tracker.emit(entity.cell, &meta);
            return true;
        }

        let (from, velocity) = (entity.pos, entity.velocity);
        let length = velocity.iter().map(|v| v * v).sum::<f64>().sqrt();
        if from[1] < f64::from(self.world.dim.min_y() - 64) || entity.age > ARROW_LIFE {
            return false;
        }
        if length > 1e-6 {
            let aim = velocity.map(|v| v / length);
            let block = self.world.raycast(from, aim, length, Aim::Solid);
            let reach = block.map_or(length, |hit| hit.distance);
            let spent = missile.arrow.as_ref().and_then(|arrow| arrow.trident).is_some_and(|trident| trident.spent);
            let passed = missile.arrow.as_ref().map_or(&[][..], |arrow| &arrow.passed);
            let struck = self.struck(from, aim, reach, missile.owner, entity.age, passed);
            let swept = Aabb::standing(from, 0.6, 0.6).swept(velocity);
            if let Some(bullet) = self.bullets_near(swept).into_iter().find(|_| !spent) {
                self.swat(bullet);
                return self.bounce(entity);
            }
            if let Some((victim, distance)) = struck.filter(|_| !spent) {
                entity.pos = std::array::from_fn(|i| from[i] + aim[i] * distance);
                return match victim {
                    Mark::Player(victim) => self.hit_player(entity, victim),
                    Mark::Mob(victim) => self.hit_mob(entity, victim),
                };
            }
            if let Some(hit) = block {
                entity.pos = std::array::from_fn(|i| from[i] + aim[i] * (hit.distance - 0.05).max(0.0));
                return self.hit_block(index, entity, hit.pos, hit.face);
            }
        }
        entity.pos = std::array::from_fn(|i| from[i] + velocity[i]);
        if !self.world.is_loaded(ChunkPos::at(entity.pos[0], entity.pos[2])) {
            return false;
        }
        let inside = entity.pos.map(|v| v.floor() as i32);
        let wet = self.data.fluid[usize::from(self.world.block(BlockPos::new(inside[0], inside[1], inside[2])))] == 1;
        let Kind::Missile(missile) = &entity.kind else { return false };
        let trident = missile.arrow.as_ref().is_some_and(|arrow| arrow.trident.is_some());
        let drag = match (wet, missile.arrow.is_some()) {
            _ if !wet || trident => 0.99,
            (false, _) => 0.99,
            (true, true) => 0.6,
            (true, false) => 0.8,
        };
        let gravity = missile.gravity(self.data.item(missile.item.id).short_name());
        entity.velocity = velocity.map(|v| v * drag);
        entity.velocity[1] -= gravity;
        self.rehome(index, entity);
        true
    }

    /// Who stands first on the path, and their distance.
    /// The first five ticks the shooter is safe, whoever is in `passed` always is.
    pub fn struck(
        &self,
        from: [f64; 3],
        aim: [f64; 3],
        reach: f64,
        owner: i32,
        age: u32,
        passed: &[i32],
    ) -> Option<(Mark, f64)> {
        let to: [f64; 3] = std::array::from_fn(|i| from[i] + aim[i] * reach);
        let path =
            Aabb { min: std::array::from_fn(|i| from[i].min(to[i])), max: std::array::from_fn(|i| from[i].max(to[i])) };
        let players = self.players_near(path.grown([0.3; 3])).into_iter().map(|pid| {
            let player = &self.players[pid];
            (Mark::Player(pid), player.entity, player.body())
        });
        let mobs = self.mobs_near(path.grown([0.3; 3])).into_iter().filter_map(|index| {
            let entity = self.entities.get(index)?;
            let Kind::Mob(mob) = &entity.kind else { return None };
            Some((index, entity, mob))
        });
        let mobs = mobs.flat_map(|(index, entity, mob)| {
            mob.targets(entity.pos).into_iter().map(move |body| (Mark::Mob(index), entity.id, body))
        });
        let props = self.props_near(path.grown([0.3; 3])).filter_map(|index| {
            let entity = self.entities.get(index)?;
            let Kind::Prop(prop) = &entity.kind else { return None };
            let solid = matches!(**prop, Prop::Cart(_) | Prop::Stand(_) | Prop::Crystal(_) | Prop::Boat(_));
            (solid || matches!(**prop, Prop::Frame(_) | Prop::Painting(_)))
                .then(|| (Mark::Mob(index), entity.id, entity.body()))
        });
        players
            .chain(mobs)
            .chain(props)
            .filter(|(_, id, _)| (age > 5 || *id != owner) && !passed.contains(id))
            .filter_map(|(mark, _, body)| Some((mark, body.grown([0.3; 3]).ray(from, aim, reach)?.0)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// Damage of an arrow by speed, bow and chance
    fn impact(&mut self, entity: &Entity, arrow: &Arrow) -> f32 {
        if arrow.trident.is_some() {
            return arrow.damage as f32;
        }
        let speed = entity.velocity.iter().map(|v| v * v).sum::<f64>().sqrt();
        let mut damage = (speed * arrow.damage).ceil() as i32;
        if arrow.critical {
            damage += self.rng.below(damage as u32 / 2 + 2) as i32;
        }
        damage as f32
    }

    fn hit_mob(&mut self, entity: &mut Entity, victim: usize) -> bool {
        let Kind::Missile(missile) = &entity.kind else { return false };
        let missile = missile.clone();
        if matches!(self.entities.get(victim).map(|e| &e.kind), Some(Kind::Prop(_))) {
            if missile.arrow.is_none() {
                self.shatter(entity, &missile);
            }
            self.hit_prop(victim, self.players.by_entity(missile.owner), 4.0, false);
            return missile.arrow.is_some_and(|arrow| arrow.trident.is_some()) && self.bounce(entity);
        }
        let Some(arrow) = &missile.arrow else {
            // Snowballs and eggs only push, but a blaze does not like the cold.
            let blaze =
                matches!(self.entities.get(victim).map(|e| &e.kind), Some(Kind::Mob(m)) if m.species.name == "blaze");
            let cold = blaze && self.data.item(missile.item.id).short_name() == "snowball";
            self.hurt_mob(victim, "thrown", if cold { 3.0 } else { 0.0 }, Some(missile.owner));
            self.shatter(entity, &missile);
            return false;
        };
        let mut damage = self.impact(entity, arrow);
        if arrow.trident.is_some()
            && let Some(Entity { kind: Kind::Mob(mob), .. }) = self.entities.get(victim)
            && self.data.tag("minecraft:entity_type", "minecraft:sensitive_to_impaling").contains(&mob.species.kind)
        {
            damage += 2.5 * level_of(&missile.item, "impaling") as f32;
        }
        if let Some(other) = self.entities.get(victim)
            && let Kind::Mob(mob) = &other.kind
            && let Some(drake) = mob.drake()
        {
            damage = softened(damage, drake.is_head(other.pos, entity.pos));
        }
        let kind = if arrow.trident.is_some() { "trident" } else { "arrow" };
        let id = self.entities.get(victim).map_or(0, |other| other.id);
        if !self.hurt_mob(victim, kind, damage, Some(missile.owner)) {
            return self.bounce(entity);
        }
        self.hit_sound(entity.pos, arrow);
        if arrow.trident.is_some() {
            self.channel(&missile.item, entity.pos);
            return self.bounce(entity);
        }
        if arrow.punch > 0 {
            self.push_mob(victim, [entity.velocity[0], entity.velocity[2]], f64::from(arrow.punch) * 0.6);
        }
        if arrow.fire {
            self.ignite_mob(victim, 100);
        }
        pierce(entity, id)
    }

    /// An arrow bounces off, a trident drops to the ground and has done its work.
    fn bounce(&mut self, entity: &mut Entity) -> bool {
        let Kind::Missile(missile) = &mut entity.kind else { return false };
        if let Some(trident) = missile.arrow.as_mut().and_then(|arrow| arrow.trident.as_mut()) {
            trident.spent = true;
            let [x, y, z] = entity.velocity;
            entity.velocity = [x * -0.01, y * -0.1, z * -0.01];
            self.tracker.emit(entity.cell, &packets::motion(entity.id, entity.velocity));
            return true;
        }
        entity.velocity = entity.velocity.map(|v| v * -0.1);
        entity.velocity.iter().any(|v| v.abs() > 0.02)
    }

    fn hit_sound(&mut self, pos: [f64; 3], arrow: &Arrow) {
        let pitch = 1.2 / (self.rng.f32() * 0.2 + 0.9);
        let (name, pitch) = match () {
            () if arrow.trident.is_some() => ("item.trident.hit", 1.0),
            () if arrow.crossbow => ("item.crossbow.hit", pitch),
            () => ("entity.arrow.hit", pitch),
        };
        self.sound(name, sound::PLAYERS, pos, 1.0, pitch);
    }

    /// May a player injure another one with a projectile?
    pub fn may_duel(&mut self, owner: Option<Pid>, victim: Pid) -> bool {
        let Some(owner) = owner.filter(|owner| *owner != victim) else { return true };
        let mut allowed = self.config.pvp && self.level.rules.pvp;
        if allowed {
            self.with_plugins(|plugin, server| allowed &= plugin.on_attack(server, owner, victim));
        }
        allowed && self.is_alive(victim)
    }

    fn hit_player(&mut self, entity: &mut Entity, victim: Pid) -> bool {
        let Kind::Missile(missile) = &entity.kind else { return false };
        let missile = missile.clone();
        let owner = self.players.by_entity(missile.owner);
        let Some(arrow) = missile.arrow else {
            self.shatter(entity, &missile);
            return false;
        };
        let duel = owner.is_some_and(|owner| owner != victim);
        if !self.may_duel(owner, victim) || !self.is_alive(victim) {
            return false;
        }
        let mut damage = self.impact(entity, &arrow);
        let foe = self.foe(missile.owner);
        if foe.is_some() {
            damage = self.scaled(damage);
        }
        let kind = if arrow.trident.is_some() { "trident" } else { "arrow" };
        let id = self.players[victim].entity;
        if !self.hurt_by(victim, kind, damage, owner, foe) {
            // Blocked by the shield or the grace period, it bounces off.
            return self.bounce(entity);
        }
        self.hit_sound(entity.pos, &arrow);
        if arrow.trident.is_some() {
            self.channel(&missile.item, entity.pos);
            return self.bounce(entity);
        }
        if duel && let Some(owner) = owner.and_then(|pid| self.players.get_mut(pid)) {
            owner.out.send(packets::game_event(packets::game::ARROW_HIT, 0.0));
        }
        if arrow.punch > 0 {
            self.push(victim, [entity.velocity[0], entity.velocity[2]], f64::from(arrow.punch) * 0.6);
        }
        if let Some(player) = self.players.get_mut(victim)
            && arrow.fire
        {
            player.ignite(100);
        }
        // Tipped arrows last an eighth as long as the potion.
        for (id, ticks, level) in missile.item.potion().into_iter().flat_map(|p| p.doses) {
            self.add_effect(victim, Effect::new((id, (ticks / 8).max(1), level)), 1.0, owner);
        }
        if self.data.item(missile.item.id).short_name() == "spectral_arrow"
            && let Some(id) = self.data.effect_id("glowing")
        {
            self.add_effect(victim, Effect::new((id, 200, 0)), 1.0, owner);
        }
        pierce(entity, id)
    }

    fn hit_block(&mut self, index: usize, entity: &mut Entity, block: BlockPos, face: usize) -> bool {
        let Kind::Missile(missile) = &mut entity.kind else { return false };
        let owner = missile.owner;
        let by_player = self.players.by_entity(owner).is_some();
        self.struck_block(block, face, entity.pos, missile.arrow.is_some());
        self.world.vibrate(entity.pos, frequency::LAND, by_player);
        if self.data.block(self.world.block(block)).short_name() == "chorus_flower" {
            self.fell_flower(owner, block);
        }
        let Some(arrow) = &mut missile.arrow else {
            let missile = missile.clone();
            // Ender pearls should not put anyone inside a wall.
            let step =
                [[0.0, -1.8, 0.0], [0.0; 3], [0.0, 0.0, -0.3], [0.0, 0.0, 0.3], [-0.3, 0.0, 0.0], [0.3, 0.0, 0.0]]
                    [face];
            entity.pos = std::array::from_fn(|i| entity.pos[i] + step[i]);
            self.shatter(entity, &missile);
            return false;
        };
        arrow.stuck = Some((block, entity.age));
        (arrow.critical, arrow.pierce) = (false, 0);
        arrow.passed = Vec::new();
        let (fire, trident, crossbow) = (arrow.fire, arrow.trident, arrow.crossbow);
        let item = trident.map(|_| missile.item.clone());
        entity.velocity = [0.0; 3];
        // Loyal tridents set off again soon.
        entity.set_resting(trident.is_none_or(|trident| trident.loyalty == 0));
        self.rehome(index, entity);
        entity.relay = Relay::new(entity.pos, entity.yaw, entity.pitch, false);
        let sync = self.sync_packet(entity.id, entity.pos, entity.yaw, entity.pitch, false);
        for packet in [sync, packets::motion(entity.id, [0.0; 3]), entity.metadata()] {
            self.tracker.emit(entity.cell, &packet);
        }
        let pitch = 1.2 / (self.rng.f32() * 0.2 + 0.9);
        let (name, pitch) = match () {
            () if trident.is_some() => ("item.trident.hit_ground", 1.0),
            () if crossbow => ("item.crossbow.hit", pitch),
            () => ("entity.arrow.hit", pitch),
        };
        self.sound(name, sound::PLAYERS, entity.pos, 1.0, pitch);
        if let Some(item) = item
            && self.data.block(self.world.block(block)).short_name().ends_with("lightning_rod")
        {
            self.channel(&item, [f64::from(block.x) + 0.5, f64::from(block.y) + 1.0, f64::from(block.z) + 0.5]);
        }
        let allowed = match self.players.by_entity(owner) {
            Some(pid) => self.may_edit(pid, block),
            None => self.level.rules.mob_griefing,
        };
        if fire && allowed {
            self.world.relight(block);
        }
        if fire && self.data.block(self.world.block(block)).short_name() == "tnt" {
            self.world.place(block, 0);
            let owner = self.players.by_entity(owner).map(|pid| self.players[pid].name().to_owned());
            self.ignite_tnt(block, 80, owner);
            return false;
        }
        true
    }

    /// Projectiles bring chorus flowers down.
    pub fn fell_flower(&mut self, owner: i32, pos: BlockPos) {
        let allowed = match self.players.by_entity(owner) {
            Some(pid) => self.may_edit(pid, pos),
            None => self.level.rules.mob_griefing,
        };
        if allowed && self.data.block(self.world.block(pos)).short_name() == "chorus_flower" {
            self.world.demolish(pos, &mut self.rng);
        }
    }

    /// Thrown items break and take effect.
    fn shatter(&mut self, entity: &Entity, missile: &Missile) {
        let [x, y, z] = entity.pos;
        let block = BlockPos::new(x.floor() as i32, y.floor() as i32, z.floor() as i32);
        let owner = self.players.by_entity(missile.owner);
        match self.data.item(missile.item.id).short_name() {
            "ender_pearl" => {
                self.follow_pearl(missile.owner, entity.pos, entity.passage.rest);
            }
            name @ ("splash_potion" | "lingering_potion") => {
                let potion = missile.item.potion().unwrap_or_default();
                let water = self.data.tag("minecraft:potion", "minecraft:douses_fire");
                if missile.item.potion_kind().is_some_and(|kind| water.contains(&kind)) {
                    self.douse(entity.pos, missile.owner);
                }
                if name == "splash_potion" {
                    self.splash(entity.pos, &potion, owner, missile.owner);
                } else {
                    self.shards(entity.pos, &potion);
                    self.linger(entity.pos, &missile.item, missile.owner);
                }
            }
            "experience_bottle" => {
                self.tracker.emit(entity.cell, &packets::level_event(2002, block, PLAIN));
                let amount = 3 + self.rng.below(5) + self.rng.below(5);
                let near = self.players_near(Aabb::standing(entity.pos, 16.0, 8.0));
                let far = |pid: &Pid| (0..3).map(|i| (self.players[*pid].pos[i] - entity.pos[i]).powi(2)).sum::<f64>();
                if let Some(pid) = near.into_iter().min_by(|a, b| far(a).total_cmp(&far(b))) {
                    self.give_experience(pid, amount as i32);
                }
            }
            // Snowballs and eggs just burst.
            _ => {
                self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 3));
            }
        }
    }

    /// Sound and particles of a bottle that breaks
    fn shards(&mut self, center: [f64; 3], potion: &Potion) {
        let instant = |id: i32| self.data.effects.get(id as usize).is_some_and(|e| e.instant);
        let event = if potion.doses.iter().any(|(id, ..)| instant(*id)) { 2007 } else { 2002 };
        let block = BlockPos::new(center[0].floor() as i32, center[1].floor() as i32, center[2].floor() as i32);
        self.tracker.emit(ChunkPos::at(center[0], center[2]), &packets::level_event(event, block, blend(potion)));
    }

    /// Distributes the effects of a splash potion, weaker with growing distance.
    fn splash(&mut self, center: [f64; 3], potion: &Potion, owner: Option<Pid>, thrower: i32) {
        self.shards(center, potion);
        let flask = Aabb::standing(center, 0.25, 0.25);
        for index in self.mobs_near(flask.grown([4.0, 2.0, 4.0])) {
            let Some(entity) = self.entities.get(index).filter(|e| e.id != thrower) else { continue };
            let share = 1.0 - flask.gap(&entity.body()) / 4.0;
            let enderman = matches!(&entity.kind, Kind::Mob(mob) if mob.species.teleports);
            for (id, _, level) in potion.doses.iter().filter(|_| share > 0.0) {
                if let Some(effect) = self.data.effects.get(*id as usize) {
                    if enderman && effect.name.ends_with("instant_damage") {
                        // They are gone before it hurts.
                        self.spook(index);
                        continue;
                    }
                    self.splash_mob(index, rc_data::short(&effect.name), *level, share, Some(thrower));
                }
            }
        }
        for pid in self.players_near(flask.grown([4.0, 2.0, 4.0])) {
            // What counts is the distance of the bodies, not of their centers.
            let share = 1.0 - flask.gap(&self.players[pid].body()) / 4.0;
            if share <= 0.0 {
                continue;
            }
            for (id, ticks, level) in &potion.doses {
                let ticks = (share * f64::from(*ticks) + 0.5) as i32;
                if self.data.effects.get(*id as usize).is_some_and(|e| e.instant) || ticks > 20 {
                    self.add_effect(pid, Effect::new((*id, ticks, *level)), share, owner);
                }
            }
        }
    }

    /// Picks up a stuck arrow. `true` if it is gone afterwards.
    pub fn take_arrow(&mut self, pid: Pid, index: usize) -> bool {
        let Some(entity) = self.entities.get(index) else { return false };
        let Kind::Missile(missile) = &entity.kind else { return false };
        let Some(Arrow { stuck, keep, trident, .. }) = missile.arrow else { return false };
        // Tridents only obey their owner, on the way back they can be caught.
        let returning = trident.is_some_and(|trident| trident.returning);
        if trident.is_some_and(|trident| trident.owner != self.players[pid].profile.id)
            || !returning && stuck.is_none_or(|(_, since)| entity.age < since + 7)
        {
            return false;
        }
        let (id, cell, mut item) = (entity.id, entity.cell, missile.item.clone());
        let player = &mut self.players[pid];
        let creative = player.mode == GameMode::Creative;
        if !creative && !(keep && player.collect(&mut item)) {
            return false;
        }
        let collector = player.entity;
        self.tracker.emit(cell, &packets::take_item(id, collector, 1));
        true
    }
}
