//! Geschosse: Pfeile und alles, was Spieler werfen.
//!
//! Die Clients berechnen die Flugbahn selbst. Der Server fliegt dieselbe Bahn mit und
//! entscheidet, was getroffen wird.

use rc_protocol::BlockPos;
use rc_world::chunk::MIN_Y;
use rc_world::item::Potion;
use rc_world::{ChunkPos, ItemStack};

use crate::combat::Mark;
use crate::effects::Effect;
use crate::entity::{Entity, Kind};
use crate::inventory::{HOTBAR, MAIN, OFFHAND};
use crate::motion::Aabb;
use crate::packets::{self, sound};
use crate::play::Aim;
use crate::player::{GameMode, Relay};
use crate::server::Server;
use crate::world::Pid;

/// Steckende Pfeile verschwinden nach dieser Zeit, Ticks
const ARROW_LIFE: u32 = 1200;
/// Farbe von Traenken ohne Wirkung
const PLAIN: i32 = -13_083_194;

#[derive(Clone, Debug)]
pub struct Missile {
    /// Entitaet des Schuetzen
    pub owner: i32,
    /// Kennung der Entitaetsart
    pub kind: i32,
    pub item: ItemStack,
    /// Nur Pfeile verletzen und bleiben stecken.
    pub arrow: Option<Arrow>,
}

#[derive(Clone, Debug)]
pub struct Arrow {
    pub damage: f64,
    pub punch: i32,
    pub fire: bool,
    pub critical: bool,
    /// Wer ihn aufhebt, bekommt ihn zurueck.
    pub keep: bool,
    /// Block, in dem er steckt, und seit wann
    pub stuck: Option<(BlockPos, u32)>,
}

impl Missile {
    fn gravity(&self, name: &str) -> f64 {
        match name {
            _ if self.arrow.is_some() => 0.05,
            "splash_potion" => 0.05,
            "experience_bottle" => 0.07,
            _ => 0.03,
        }
    }
}

/// Blickwinkel eines fliegenden Geschosses.
pub fn heading(velocity: [f64; 3]) -> (f32, f32) {
    let [x, y, z] = velocity;
    (x.atan2(z).to_degrees() as f32, y.atan2(x.hypot(z)).to_degrees() as f32)
}

/// Mittlere Farbe aller Wirkungen, staerkere zaehlen mehr.
fn blend(potion: &Potion) -> i32 {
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
    /// Wirft den Gegenstand in der Hand. `false`, wenn er sich nicht werfen laesst.
    pub fn throw_item(&mut self, pid: Pid, offhand: bool, name: &str) -> bool {
        let (kind, speed, lift) = match name {
            "snowball" => ("snowball", 1.5, 0.0),
            "egg" | "blue_egg" | "brown_egg" => ("egg", 1.5, 0.0),
            "ender_pearl" => ("ender_pearl", 1.5, 0.0),
            "splash_potion" => ("splash_potion", 0.5, -20.0),
            "experience_bottle" => ("experience_bottle", 0.7, -20.0),
            _ => return false,
        };
        let item = self.players[pid].hand(offhand).with_count(1);
        let (pos, pitch) = (self.players[pid].pos, 0.4 / (self.rng.f32() * 0.4 + 0.8));
        self.sound(&format!("entity.{kind}.throw"), sound::PLAYERS, pos, 0.5, pitch);
        self.launch(pid, kind, item, (speed, lift), None);
        self.consume(pid, offhand);
        true
    }

    /// Platz des Pfeils, den ein Bogen als Naechstes verschiesst.
    pub fn ammunition(&self, pid: Pid) -> Option<usize> {
        let player = &self.players[pid];
        let held = HOTBAR + player.held;
        let slots = [OFFHAND, held].into_iter().chain(HOTBAR..HOTBAR + 9).chain(MAIN..HOTBAR);
        let fits = |slot: &usize| {
            let item = &player.items[*slot];
            !item.is_empty() && self.data.item(item.id).short_name().ends_with("arrow")
        };
        slots.into_iter().find(fits)
    }

    /// Laesst die gespannte Sehne los.
    pub fn release_bow(&mut self, pid: Pid) {
        let Some((since, offhand)) = self.players[pid].drawing else { return };
        let bow = self.players[pid].hand(offhand).clone();
        if self.data.item(bow.id).short_name() != "bow" {
            return;
        }
        let drawn = (self.world.tick - since) as f64 / 20.0;
        let power = ((drawn * drawn + drawn * 2.0) / 3.0).min(1.0);
        let creative = self.players[pid].mode == GameMode::Creative;
        let slot = self.ammunition(pid);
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
            stuck: None,
        };
        let kind = if self.data.item(item.id).short_name() == "spectral_arrow" { "spectral_arrow" } else { "arrow" };
        self.launch(pid, kind, item, (power * 3.0, 0.0), Some(arrow));
        if !free && let Some(slot) = slot {
            self.players[pid].items[slot].split(1);
        }
        self.wear_hand(pid, offhand, 1);
        let (pos, pitch) = (self.players[pid].pos, 1.0 / (self.rng.f32() * 0.4 + 1.2) + power as f32 * 0.5);
        self.sound("entity.arrow.shoot", sound::PLAYERS, pos, 1.0, pitch);
    }

    fn launch(&mut self, pid: Pid, kind: &str, item: ItemStack, (speed, lift): (f64, f32), arrow: Option<Arrow>) {
        let Some(kind) = self.data.registry_id("minecraft:entity_type", &format!("minecraft:{kind}")) else { return };
        let player = &self.players[pid];
        let (yaw, pitch) = (f64::from(player.yaw).to_radians(), f64::from(player.pitch).to_radians());
        let raised = f64::from(player.pitch + lift).to_radians();
        let aim = [-yaw.sin() * pitch.cos(), -raised.sin(), yaw.cos() * pitch.cos()];
        let length = aim.iter().map(|v| v * v).sum::<f64>().sqrt().max(1e-6);
        // Der Schwung des Werfenden kommt hinzu.
        let own: [f64; 3] = std::array::from_fn(|i| (player.pos[i] - player.before[i]).clamp(-1.0, 1.0));
        let own = [own[0], if player.ground { 0.0 } else { own[1] }, own[2]];
        let ([x, y, z], owner) = (player.eyes(), player.entity);
        let velocity = std::array::from_fn(|i| {
            let spread = 0.017_227_5 * (self.rng.f64() - self.rng.f64());
            (aim[i] / length + spread) * speed + own[i]
        });
        self.spawn(Kind::Missile(Box::new(Missile { owner, kind, item, arrow })), [x, y - 0.1, z], velocity);
    }

    /// Bewegt ein Geschoss. `false`, wenn es verschwindet.
    pub fn tick_missile(&mut self, index: usize, entity: &mut Entity) -> bool {
        let Kind::Missile(missile) = &mut entity.kind else { return false };
        if let Some(arrow) = &mut missile.arrow
            && let Some((block, since)) = arrow.stuck
        {
            if entity.age > since + ARROW_LIFE {
                return false;
            }
            if self.world.get(block).is_none_or(|state| !self.data.collision(state).is_empty()) {
                return true;
            }
            // Der Halt ist weg, er faellt weiter.
            arrow.stuck = None;
            entity.velocity = [0.0, -0.05, 0.0];
            entity.set_resting(false);
            let meta = entity.metadata();
            self.tracker.emit(entity.cell, &meta);
            return true;
        }

        let (from, velocity) = (entity.pos, entity.velocity);
        let length = velocity.iter().map(|v| v * v).sum::<f64>().sqrt();
        if from[1] < f64::from(MIN_Y - 64) || entity.age > ARROW_LIFE {
            return false;
        }
        if length > 1e-6 {
            let aim = velocity.map(|v| v / length);
            let block = self.world.raycast(from, aim, length, Aim::Solid);
            let reach = block.map_or(length, |hit| hit.distance);
            if let Some((victim, distance)) = self.struck(from, aim, reach, missile.owner, entity.age) {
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
        let drag = match (wet, missile.arrow.is_some()) {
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

    /// Wer als Erstes auf der Strecke steht, und seine Entfernung.
    fn struck(&self, from: [f64; 3], aim: [f64; 3], reach: f64, owner: i32, age: u32) -> Option<(Mark, f64)> {
        let to: [f64; 3] = std::array::from_fn(|i| from[i] + aim[i] * reach);
        let path =
            Aabb { min: std::array::from_fn(|i| from[i].min(to[i])), max: std::array::from_fn(|i| from[i].max(to[i])) };
        let players = self.players_near(path.grown([0.3; 3])).into_iter().map(|pid| {
            let player = &self.players[pid];
            (Mark::Player(pid), player.entity, player.body())
        });
        let mobs = self.mobs_near(path.grown([0.3; 3])).into_iter().filter_map(|index| {
            let entity = self.entities.get(index)?;
            Some((Mark::Mob(index), entity.id, entity.body()))
        });
        players
            .chain(mobs)
            .filter(|(_, id, _)| age > 5 || *id != owner)
            .filter_map(|(mark, _, body)| Some((mark, body.grown([0.3; 3]).ray(from, aim, reach)?.0)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// Schaden eines Pfeils nach Tempo, Bogen und Zufall
    fn impact(&mut self, entity: &Entity, arrow: &Arrow) -> f32 {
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
        let Some(arrow) = &missile.arrow else {
            // Schneebaelle und Eier stossen nur.
            self.hurt_mob(victim, "thrown", 0.0, Some(missile.owner));
            self.shatter(entity, &missile);
            return false;
        };
        let damage = self.impact(entity, arrow);
        if !self.hurt_mob(victim, "arrow", damage, Some(missile.owner)) {
            entity.velocity = entity.velocity.map(|v| v * -0.1);
            return entity.velocity.iter().any(|v| v.abs() > 0.02);
        }
        let pitch = 1.2 / (self.rng.f32() * 0.2 + 0.9);
        self.sound("entity.arrow.hit", sound::PLAYERS, entity.pos, 1.0, pitch);
        if arrow.punch > 0 {
            self.push_mob(victim, [entity.velocity[0], entity.velocity[2]], f64::from(arrow.punch) * 0.6);
        }
        if arrow.fire {
            self.ignite_mob(victim, 100);
        }
        false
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
        let mut allowed = !duel || self.config.pvp && self.level.rules.pvp;
        if allowed
            && duel
            && let Some(owner) = owner
        {
            self.with_plugins(|plugin, server| allowed &= plugin.on_attack(server, owner, victim));
        }
        if !allowed || !self.is_alive(victim) {
            return false;
        }
        let mut damage = self.impact(entity, &arrow);
        let foe = self.foe(missile.owner);
        if foe.is_some() {
            damage = self.scaled(damage);
        }
        if !self.hurt_by(victim, "arrow", damage, owner, foe) {
            // Vom Schild oder von der Schonzeit abgewehrt, er prallt ab.
            entity.velocity = entity.velocity.map(|v| v * -0.1);
            return entity.velocity.iter().any(|v| v.abs() > 0.02);
        }
        let pitch = 1.2 / (self.rng.f32() * 0.2 + 0.9);
        self.sound("entity.arrow.hit", sound::PLAYERS, entity.pos, 1.0, pitch);
        if duel && let Some(owner) = owner.and_then(|pid| self.players.get_mut(pid)) {
            owner.out.send(packets::game_event(packets::game::ARROW_HIT, 0.0));
        }
        if arrow.punch > 0 {
            self.push(victim, [entity.velocity[0], entity.velocity[2]], f64::from(arrow.punch) * 0.6);
        }
        if let Some(player) = self.players.get_mut(victim)
            && arrow.fire
        {
            player.fire = player.fire.max(100);
        }
        // Getraenkte Pfeile wirken ein Achtel so lange wie der Trank.
        for (id, ticks, level) in missile.item.potion().into_iter().flat_map(|p| p.doses) {
            self.add_effect(victim, Effect::new((id, (ticks / 8).max(1), level)), 1.0, owner);
        }
        if self.data.item(missile.item.id).short_name() == "spectral_arrow"
            && let Some(id) = self.data.effect_id("glowing")
        {
            self.add_effect(victim, Effect::new((id, 200, 0)), 1.0, owner);
        }
        false
    }

    fn hit_block(&mut self, index: usize, entity: &mut Entity, block: BlockPos, face: usize) -> bool {
        let Kind::Missile(missile) = &mut entity.kind else { return false };
        let owner = missile.owner;
        let Some(arrow) = &mut missile.arrow else {
            let missile = missile.clone();
            // Enderperlen sollen niemanden in der Wand absetzen.
            let step =
                [[0.0, -1.8, 0.0], [0.0; 3], [0.0, 0.0, -0.3], [0.0, 0.0, 0.3], [-0.3, 0.0, 0.0], [0.3, 0.0, 0.0]]
                    [face];
            entity.pos = std::array::from_fn(|i| entity.pos[i] + step[i]);
            self.shatter(entity, &missile);
            return false;
        };
        arrow.stuck = Some((block, entity.age));
        arrow.critical = false;
        let fire = arrow.fire;
        entity.velocity = [0.0; 3];
        entity.set_resting(true);
        self.rehome(index, entity);
        entity.relay = Relay::new(entity.pos, entity.yaw, entity.pitch, false);
        let sync = self.sync_packet(entity.id, entity.pos, entity.yaw, entity.pitch, false);
        for packet in [sync, packets::motion(entity.id, [0.0; 3]), entity.metadata()] {
            self.tracker.emit(entity.cell, &packet);
        }
        let pitch = 1.2 / (self.rng.f32() * 0.2 + 0.9);
        self.sound("entity.arrow.hit", sound::PLAYERS, entity.pos, 1.0, pitch);
        if fire && self.data.block(self.world.block(block)).short_name() == "tnt" {
            self.world.place(block, 0);
            let owner = self.players.by_entity(owner).map(|pid| self.players[pid].name().to_owned());
            self.ignite_tnt(block, 80, owner);
            return false;
        }
        true
    }

    /// Geworfenes zerbricht und wirkt.
    fn shatter(&mut self, entity: &Entity, missile: &Missile) {
        let [x, y, z] = entity.pos;
        let block = BlockPos::new(x.floor() as i32, y.floor() as i32, z.floor() as i32);
        let owner = self.players.by_entity(missile.owner);
        match self.data.item(missile.item.id).short_name() {
            "ender_pearl" => {
                let Some(pid) = owner.filter(|pid| self.is_alive(*pid)) else { return };
                self.wake(pid);
                let (yaw, pitch) = (self.players[pid].yaw, self.players[pid].pitch);
                self.teleport(pid, entity.pos, yaw, pitch);
                self.sound("entity.player.teleport", sound::PLAYERS, entity.pos, 1.0, 1.0);
                if self.level.rules.fall_damage {
                    self.hurt(pid, "ender_pearl", 5.0, None);
                }
            }
            "splash_potion" => {
                self.splash(entity.pos, &missile.item.potion().unwrap_or_default(), owner, missile.owner);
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
            // Schneebaelle und Eier zerplatzen nur.
            _ => {
                self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 3));
            }
        }
    }

    /// Verteilt die Wirkungen eines Wurftranks, mit wachsendem Abstand schwaecher.
    fn splash(&mut self, center: [f64; 3], potion: &Potion, owner: Option<Pid>, thrower: i32) {
        let instant = |id: i32| self.data.effects.get(id as usize).is_some_and(|e| e.instant);
        let event = if potion.doses.iter().any(|(id, ..)| instant(*id)) { 2007 } else { 2002 };
        let block = BlockPos::new(center[0].floor() as i32, center[1].floor() as i32, center[2].floor() as i32);
        self.tracker.emit(ChunkPos::at(center[0], center[2]), &packets::level_event(event, block, blend(potion)));
        let flask = Aabb::standing(center, 0.25, 0.25);
        for index in self.mobs_near(flask.grown([4.0, 2.0, 4.0])) {
            let Some(entity) = self.entities.get(index).filter(|e| e.id != thrower) else { continue };
            let share = 1.0 - flask.gap(&entity.body()) / 4.0;
            for (id, _, level) in potion.doses.iter().filter(|_| share > 0.0) {
                if let Some(effect) = self.data.effects.get(*id as usize) {
                    self.splash_mob(index, rc_data::short(&effect.name), *level, share, Some(thrower));
                }
            }
        }
        for pid in self.players_near(flask.grown([4.0, 2.0, 4.0])) {
            // Es zaehlt der Abstand der Koerper, nicht der ihrer Mitten.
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

    /// Hebt einen steckenden Pfeil auf. `true`, wenn er danach weg ist.
    pub fn take_arrow(&mut self, pid: Pid, index: usize) -> bool {
        let Some(entity) = self.entities.get(index) else { return false };
        let Kind::Missile(missile) = &entity.kind else { return false };
        let Some(Arrow { stuck: Some((_, since)), keep, .. }) = missile.arrow else { return false };
        if entity.age < since + 7 {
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
