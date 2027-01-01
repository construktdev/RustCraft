//! What happens to players over time: hunger, breath, fire, sleep.

use rc_protocol::{BlockPos, Text};
use rc_world::{ChunkPos, Dim};

use crate::blocks::{Hazard, face_of, opposite, step};
use crate::combat::Blame;
use crate::entity::Kind;
use crate::inventory::ARMOR;
use crate::level::DAY;
use crate::mobs::block_at;
use crate::motion::Aabb;
use crate::packets::{self, Meta, sound};
use crate::player::{GameMode, MAX_AIR, Pose, WIDTH};
use crate::server::Server;
use crate::stats::Criterion;
use crate::world::Pid;

/// The average number of blocks per tick someone may move.
const WALK: f64 = 0.75;
const FLY: f64 = 2.6;
const GLIDE: f64 = 4.0;

impl Server {
    pub fn tick_player(&mut self, pid: Pid) {
        let tick = self.world.tick;
        let Some(player) = self.players.get_mut(pid) else { return };
        if player.link.is_closed() {
            self.leave(pid);
            return;
        }
        let allowed = self.config.settings.chat.messages_per_ten_seconds.max(1) as f32;
        player.chat_credit = (player.chat_credit + allowed / 200.0).min(allowed);
        let rate = if player.flying || player.mode == GameMode::Spectator { FLY } else { WALK };
        let vehicle = player.vehicle.and_then(|id| self.entities.get(self.entities.by_id(id)?));
        // Mounts are faster than their riders.
        let rate = match () {
            // Boats glide over ice faster than anything else.
            () if vehicle.is_some_and(|v| matches!(v.kind, Kind::Prop(_))) => rate.max(GLIDE),
            () if vehicle.is_some() => rate.max(1.6),
            // Out of a dive, elytra are a lot faster.
            () if player.soar.gliding > 0 => rate.max(GLIDE),
            () => rate,
        };
        let rate = rate * player.affected("movement_speed", 1.0).max(1.0);
        player.budget = (player.budget + rate).min(rate * 40.0);
        if let Some((_, at)) = player.teleport
            && tick >= at + 40
        {
            // The confirmation did not arrive, perhaps the client was still loading.
            let (pos, yaw, pitch) = (player.pos, player.yaw, player.pitch);
            self.teleport(pid, pos, yaw, pitch);
        }
        if self.players[pid].reviving {
            self.respawn(pid);
        }
        if self.is_alive(pid) {
            self.tick_glide(pid);
            self.tick_spin(pid);
        }
        if self.is_alive(pid) {
            self.tick_spear(pid);
            self.tick_boots(pid);
        }
        self.update_pose(pid);
        if self.is_alive(pid) {
            self.pick_up(pid);
            self.tick_digging(pid);
        }
        if self.is_alive(pid) {
            self.tick_consuming(pid);
            self.tick_effects(pid);
        }
        if self.is_alive(pid) {
            self.tick_dangers(pid);
        }
        if self.is_alive(pid) {
            self.tick_hunger(pid);
        }
        self.consult_maps(pid);
        self.sync_vitals(pid);
        if let Some(player) = self.players.get_mut(pid) {
            player.trail = [player.pos, player.trail[0], player.trail[1]];
            self.tick_passage(pid);
        }
    }

    /// Determines the pose. If it does not fit the space, the next smaller one.
    fn update_pose(&mut self, pid: Pid) {
        let player = &self.players[pid];
        let moved = player.pos != player.before;
        let wanted = match () {
            () if !player.alive() => Pose::Dying,
            () if player.sleeping.is_some() => Pose::Sleeping,
            () if player.mode == GameMode::Spectator || player.flying => Pose::Standing,
            () if player.sprinting && self.eyes_in_water(pid) => Pose::Swimming,
            () if player.soar.gliding > 0 => Pose::Gliding,
            () if player.soar.spin.is_some() => Pose::Spinning,
            () if player.sneaking => Pose::Sneaking,
            () => Pose::Standing,
        };
        let pose = if matches!(wanted, Pose::Dying | Pose::Sleeping) {
            wanted
        } else if !moved && wanted == player.pose {
            return;
        } else {
            let fits =
                |pose: &Pose| !self.world.collides(Aabb::standing(player.pos, WIDTH - 2e-3, pose.height() - 1e-3));
            let options = [wanted, Pose::Sneaking, Pose::Swimming];
            options.into_iter().filter(|p| p.height() <= wanted.height()).find(fits).unwrap_or(wanted)
        };
        let player = &mut self.players[pid];
        player.pose = pose;
        player.before = player.pos;
    }

    fn tick_dangers(&mut self, pid: Pid) {
        let tick = self.world.tick;
        let player = &self.players[pid];
        if player.mode == GameMode::Spectator {
            return;
        }
        let (pos, moved) = (player.pos, player.pos != player.before);
        if pos[1] < f64::from(self.world.dim.min_y() - 64) {
            self.hurt(pid, "out_of_world", 4.0, None);
            return;
        }
        if !player.mode.mortal() {
            self.players[pid].fire = 0;
            self.players[pid].air = MAX_AIR;
            return;
        }
        let rules = (self.level.rules.fire_damage, self.level.rules.drowning_damage);
        let (mut wet, mut lava, mut danger) = (false, false, Hazard::None);
        for block in player.body().blocks() {
            let state = self.world.block(block);
            if self.data.is_air(state) {
                continue;
            }
            match self.data.fluid[usize::from(state)] {
                1 => wet = true,
                2 => lava = true,
                _ => {
                    wet |= self.world.waterlogged(state);
                    let hazard = self.tables.of(self.data, state).hazard;
                    if hazard != Hazard::None {
                        danger = hazard;
                    }
                }
            }
        }
        let lit = |server: &Self, block: BlockPos| server.data.prop(server.world.block(block), "lit") != Some("false");
        let under = BlockPos::new(pos[0].floor() as i32, (pos[1] - 0.05).floor() as i32, pos[2].floor() as i32);
        let floor = self.tables.of(self.data, self.world.block(under)).hazard;
        let (ground, sneaking, block) = (player.ground, player.sneaking, player.block());

        if lava && rules.0 {
            self.players[pid].ignite(300);
            self.hurt(pid, "lava", 4.0, None);
        }
        match danger {
            Hazard::Fire if rules.0 => {
                let player = &mut self.players[pid];
                player.ignite(160);
                self.hurt(pid, "in_fire", 1.0, None);
            }
            Hazard::Cactus => _ = self.hurt(pid, "cactus", 1.0, None),
            Hazard::Berries if moved && self.data.prop(self.world.block(block), "age") != Some("0") => {
                self.hurt(pid, "sweet_berry_bush", 1.0, None);
            }
            _ => {}
        }
        if ground && rules.0 && self.is_alive(pid) {
            match floor {
                Hazard::Magma if !sneaking => _ = self.hurt(pid, "hot_floor", 1.0, None),
                Hazard::Campfire if lit(self, under) => _ = self.hurt(pid, "campfire", 1.0, None),
                _ => {}
            }
        }
        if !self.is_alive(pid) {
            return;
        }
        let rained = self.pours() && self.world.surface(block.x, block.z).is_some_and(|top| top <= block.y);
        let player = &mut self.players[pid];
        if player.fire > 0 {
            if wet || rained || !rules.0 {
                player.fire = 0;
                if wet {
                    self.sound("entity.generic.extinguish_fire", sound::PLAYERS, pos, 0.7, 1.6);
                }
            } else {
                player.fire -= 1;
                if player.fire % 20 == 0 && !lava {
                    self.hurt(pid, "on_fire", 1.0, None);
                }
            }
        }
        if !self.is_alive(pid) {
            return;
        }

        let gills = |name: &&str| self.players[pid].effects.level(name) > 0;
        let breathes = ["water_breathing", "conduit_power", "breath_of_the_nautilus"].iter().any(gills);
        let bubbles = self.world.block_id_at(block_at(self.players[pid].eyes())) == self.tables.bubbles;
        if !breathes && !bubbles && self.eyes_in_water(pid) {
            let player = &mut self.players[pid];
            let respiration = player.enchantment(&player.items[ARMOR], "respiration").max(0) as u32;
            if self.rng.below(respiration + 1) == 0 {
                player.air -= 1;
            }
            if player.air <= -20 {
                player.air = 0;
                if rules.1 {
                    self.hurt(pid, "drown", 2.0, None);
                }
            }
        } else {
            let player = &mut self.players[pid];
            player.air = (player.air + 4).min(MAX_AIR);
        }
        if self.is_alive(pid) && tick.is_multiple_of(10) {
            let [x, y, z] = self.players[pid].eyes().map(|v| v.floor() as i32);
            let state = self.world.block(BlockPos::new(x, y, z));
            if self.data.has(state, rc_data::state_flags::FULL_OPAQUE) && self.data.is_full_cube(state) {
                self.hurt(pid, "in_wall", 1.0, None);
            }
        }
    }

    fn tick_hunger(&mut self, pid: Pid) {
        let (tick, difficulty) = (self.world.tick, self.level.difficulty);
        let regenerates = self.level.rules.natural_health_regeneration;
        let player = &mut self.players[pid];
        if !player.mode.mortal() {
            return;
        }
        if player.exhaustion > 4.0 {
            player.exhaustion -= 4.0;
            if player.saturation > 0.0 {
                player.saturation = (player.saturation - 1.0).max(0.0);
            } else if difficulty > 0 {
                player.food = (player.food - 1).max(0);
            }
        }
        let hurt = player.health < player.max_health();
        if difficulty == 0 && regenerates {
            if hurt && tick % 20 == 0 {
                player.heal(1.0);
            }
            if player.food < 20 && tick % 10 == 0 {
                player.food += 1;
            }
        }
        if regenerates && hurt && player.saturation > 0.0 && player.food >= 20 {
            player.food_timer += 1;
            if player.food_timer >= 10 {
                let spent = player.saturation.min(6.0);
                player.heal(spent / 6.0);
                player.exhaust(spent);
                player.food_timer = 0;
            }
        } else if regenerates && hurt && player.food >= 18 {
            player.food_timer += 1;
            if player.food_timer >= 80 {
                player.heal(1.0);
                player.exhaust(6.0);
                player.food_timer = 0;
            }
        } else if player.food <= 0 {
            player.food_timer += 1;
            if player.food_timer >= 80 {
                player.food_timer = 0;
                // On "easy" ten points remain, on "normal" one.
                let floor = [f32::MAX, 10.0, 1.0, 0.0][difficulty.clamp(0, 3) as usize];
                if player.health > floor {
                    self.hurt(pid, "starve", 1.0, None);
                }
            }
        } else {
            player.food_timer = 0;
        }
    }

    /// Sends players their own values as soon as they change.
    fn sync_vitals(&mut self, pid: Pid) {
        let Some(player) = self.players.get_mut(pid) else { return };
        let now = (player.health, player.food, player.saturation);
        if now != player.shown_health {
            player.shown_health = now;
            player.out.send(packets::health(now.0, now.1, now.2));
        }
        if player.absorption != player.shown_absorption {
            player.shown_absorption = player.absorption;
            let packet = Meta::new(player.entity).float(17, player.absorption).finish();
            player.out.send(packet.clone());
            self.tracker.emit_from(&mut self.players, pid, &packet);
        }
        let Some(player) = self.players.get_mut(pid) else { return };
        if player.air != player.shown_air {
            player.shown_air = player.air;
            player.out.send(Meta::new(player.entity).varint(1, player.air).finish());
        }
        if (player.fire > 0) != player.shown_fire {
            player.shown_fire = player.fire > 0;
            player.out.send(Meta::new(player.entity).byte(0, player.visible_flags()).finish());
        }
        if let Some(impulse) = player.impulse.take() {
            // The push makes the player faster than they could run on their own.
            player.budget += 20.0 * impulse.iter().map(|v| v.abs()).sum::<f64>();
            let (entity, cell) = (player.entity, player.cell);
            if let Some(cell) = cell {
                self.tracker.emit(cell, &packets::motion(entity, impulse));
            }
        }
    }

    /// Attributes that depend on equipment and enchantments. The client uses them to compute its
    /// mining speed, reach and attack cooldown.
    pub fn update_attributes(&mut self, pid: Pid) {
        let player = &self.players[pid];
        let hand = player.hand(false);
        let item = self.data.item(hand.id);
        let speed = if hand.is_empty() { 0.0 } else { f64::from(item.attack_speed) };
        let (armor, toughness) = player.armor_points(self.data);
        let creative = player.mode == GameMode::Creative;
        let level = |slot: usize, name: &str| f64::from(player.enchantment(&player.items[ARMOR + slot], name));
        let efficiency = player.enchantment(hand, "efficiency");
        let mining = if efficiency > 0 { f64::from(efficiency * efficiency + 1) } else { 0.0 };
        // Only the server knows the attack damage, clients do not receive it.
        let values = [
            ("attack_speed", 4.0, speed),
            ("armor", 0.0, f64::from(armor)),
            ("armor_toughness", 0.0, f64::from(toughness)),
            ("block_interaction_range", 4.5, if creative { 0.5 } else { 0.0 }),
            ("entity_interaction_range", 3.0, if creative { 2.0 } else { 0.0 }),
            ("mining_efficiency", 0.0, mining),
            ("submerged_mining_speed", 0.2, if level(0, "aqua_affinity") > 0.0 { 0.8 } else { 0.0 }),
            ("water_movement_efficiency", 0.0, level(3, "depth_strider") / 3.0),
            ("movement_efficiency", 0.0, if player.soul > 0 { 1.0 } else { 0.0 }),
            ("sneaking_speed", 0.3, (0.15 * level(2, "swift_sneak")).min(0.7)),
        ];
        self.send_attributes(pid, &values);
    }

    /// Sends attributes as name, base value and bonus, including modifiers from effects.
    pub fn send_attributes(&mut self, pid: Pid, values: &[(&str, f64, f64)]) {
        let player = &mut self.players[pid];
        let list: Vec<_> = values
            .iter()
            .filter_map(|(name, base, bonus)| {
                let id = self.data.registry_id("minecraft:attribute", &format!("minecraft:{name}"))?;
                let mut modifiers = player.effects.modifiers(name);
                if *bonus != 0.0 {
                    modifiers.push(("rustcraft:bonus".into(), *bonus, 0));
                }
                if *name == "movement_speed" && player.sprinting {
                    // The client factors in sprinting itself, otherwise the packet would erase it.
                    modifiers.push(("minecraft:sprinting".into(), f64::from(0.3f32), 2));
                }
                Some((id, *base, modifiers))
            })
            .collect();
        let packet = packets::attributes(player.entity, &list);
        player.out.send(packet);
    }

    // ---- Sleeping --------------------------------------------------------------------

    pub fn sleep(&mut self, pid: Pid, pos: BlockPos, state: u16) {
        let data = self.data;
        let facing = face_of(data.prop(state, "facing").unwrap_or("north"));
        let head = if data.prop(state, "part") == Some("head") { pos } else { step(pos, facing) };
        let bed = self.world.block(head);
        if data.block_of[usize::from(bed)] != data.block_of[usize::from(state)] {
            return;
        }
        let overlay = |server: &mut Self, key: &str| {
            let text = Text::translate(key, Vec::new());
            server.players[pid].out.send(packets::system_chat(&text, true));
        };
        if self.world.dim != Dim::Overworld {
            self.world.place(head, 0);
            let foot = step(head, opposite(facing));
            if data.block_of[usize::from(self.world.block(foot))] == data.block_of[usize::from(bed)] {
                self.world.place(foot, 0);
            }
            self.backfire(head);
            return;
        }
        let player = &mut self.players[pid];
        if player.sleeping.is_some() || !player.alive() {
            return;
        }
        let [x, y, z] = player.pos;
        let near = |p: BlockPos| {
            (x - f64::from(p.x) - 0.5).abs() <= 3.0
                && (y - f64::from(p.y)).abs() <= 2.0
                && (z - f64::from(p.z) - 0.5).abs() <= 3.0
        };
        if !near(head) && !near(step(head, opposite(facing))) {
            overlay(self, "block.minecraft.bed.too_far_away");
            return;
        }
        if player.respawn != Some(head) || player.respawn_dim != player.dim {
            (player.respawn, player.respawn_dim) = (Some(head), player.dim);
            player.message(Text::translate("block.minecraft.set_spawn", Vec::new()));
        }
        if self.level.is_day() && self.level.thunder < 0.9 {
            overlay(self, "block.minecraft.bed.no_sleep");
            return;
        }
        if data.prop(bed, "occupied") == Some("true") {
            overlay(self, "block.minecraft.bed.occupied");
            return;
        }
        self.world.place(head, data.with(bed, "occupied", "true"));
        let tick = self.world.tick;
        let player = &mut self.players[pid];
        player.sleeping = Some((head, tick));
        self.board.restart(player.name(), Criterion::Custom("time_since_rest"));
        self.board.tally(player.name(), Criterion::Custom("sleep_in_bed"), 1);
        player.pose = Pose::Sleeping;
        player.pos = [f64::from(head.x) + 0.5, f64::from(head.y) + 0.6875, f64::from(head.z) + 0.5];
        (player.fall, player.sprinting) = (0.0, false);
        let metadata = player.metadata();
        player.out.send(metadata.clone());
        self.tracker.emit_from(&mut self.players, pid, &metadata);
        self.announce_sleepers();
    }

    /// A place to sleep or to return to that does not work in this dimension
    fn backfire(&mut self, pos: BlockPos) {
        let center = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
        self.blast(center, 5.0, Blame::Place, true, true);
    }

    /// Charges the respawn anchor, or chooses it as the place to return to. `false` if it does nothing.
    pub fn use_anchor(&mut self, pid: Pid, pos: BlockPos, state: u16) -> bool {
        let charges = self.world.number(state, "charges");
        let center = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
        let player = &self.players[pid];
        let fuel = |offhand: &bool| self.data.item(player.hand(*offhand).id).short_name() == "glowstone";
        if charges < 4
            && let Some(hand) = [false, true].into_iter().find(fuel)
        {
            self.world.place(pos, self.world.numbered(state, "charges", charges + 1));
            self.sound("block.respawn_anchor.charge", sound::BLOCKS, center, 1.0, 1.0);
            self.consume(pid, hand);
            return true;
        }
        if charges == 0 {
            return false;
        }
        if self.world.dim != Dim::Nether {
            self.world.place(pos, 0);
            self.backfire(pos);
            return true;
        }
        let player = &mut self.players[pid];
        if player.respawn != Some(pos) || player.respawn_dim != Dim::Nether {
            (player.respawn, player.respawn_dim) = (Some(pos), Dim::Nether);
            player.message(Text::translate("block.minecraft.set_spawn", Vec::new()));
            self.sound("block.respawn_anchor.set_spawn", sound::BLOCKS, center, 1.0, 1.0);
        }
        true
    }

    /// Where someone comes back to life at their bed or anchor, which costs the latter a charge.
    /// `None` if there is nothing left of it.
    pub fn revival(&mut self, place: BlockPos, spare: bool) -> Option<[f64; 3]> {
        let state = self.world.get(place)?;
        if self.data.block(state).short_name() != "respawn_anchor" {
            return self.beside_bed(place);
        }
        let charges = self.world.number(state, "charges");
        if charges == 0 || self.world.dim != Dim::Nether {
            return None;
        }
        let around = [(0, -1), (-1, 0), (0, 1), (1, 0), (-1, -1), (1, -1), (-1, 1), (1, 1)];
        let spots = [0, -1, 1].into_iter().flat_map(|y| around.map(|(x, z)| place.offset(x, y, z)));
        let pos = spots.chain([place.offset(0, 1, 0)]).find_map(|at| self.stand(at))?;
        if spare {
            return Some(pos);
        }
        self.world.place(place, self.world.numbered(state, "charges", charges - 1));
        let center = [place.x, place.y, place.z].map(|v| f64::from(v) + 0.5);
        self.sound("block.respawn_anchor.deplete", sound::BLOCKS, center, 1.0, 1.0);
        Some(pos)
    }

    /// Room for a player on firm ground in this cell
    fn stand(&self, at: BlockPos) -> Option<[f64; 3]> {
        let pos = [f64::from(at.x) + 0.5, f64::from(at.y), f64::from(at.z) + 0.5];
        let free = !self.world.collides(Aabb::standing(pos, WIDTH, 1.8));
        let firm = self.world.collides(Aabb::standing([pos[0], pos[1] - 0.1, pos[2]], WIDTH, 0.1));
        let dry = self.data.fluid[usize::from(self.world.block(at))] == 0;
        (free && firm && dry).then_some(pos)
    }

    pub fn wake(&mut self, pid: Pid) {
        let Some((bed, _)) = self.players.get_mut(pid).and_then(|p| p.sleeping.take()) else { return };
        let state = self.world.block(bed);
        self.world.place(bed, self.data.with(state, "occupied", "false"));
        let pos =
            self.beside_bed(bed).unwrap_or([f64::from(bed.x) + 0.5, f64::from(bed.y) + 0.6, f64::from(bed.z) + 0.5]);
        let player = &mut self.players[pid];
        player.pose = if player.alive() { Pose::Standing } else { Pose::Dying };
        let (entity, yaw, cell) = (player.entity, player.yaw, player.cell);
        let metadata = player.metadata();
        player.out.send(metadata.clone());
        self.tracker.emit_from(&mut self.players, pid, &metadata);
        if let Some(cell) = cell {
            self.tracker.emit(cell, &packets::animate(entity, 0));
        }
        self.teleport(pid, pos, yaw, 0.0);
    }

    /// Free place next to a bed, `None` if there is no longer one.
    pub fn beside_bed(&self, bed: BlockPos) -> Option<[f64; 3]> {
        let state = self.world.get(bed)?;
        if !self.data.block(state).short_name().ends_with("_bed") {
            return None;
        }
        let facing = face_of(self.data.prop(state, "facing").unwrap_or("north"));
        let foot = step(bed, opposite(facing));
        for center in [bed, foot] {
            for i in 0..9 {
                let spot = center.offset(i % 3 - 1, 0, i / 3 - 1);
                for y in [0, -1, 1] {
                    if let Some(pos) = self.stand(spot.offset(0, y, 0)) {
                        return Some(pos);
                    }
                }
            }
        }
        Some([f64::from(bed.x) + 0.5, f64::from(bed.y) + 0.6, f64::from(bed.z) + 0.5])
    }

    /// Sleeping players and how many are needed for a time skip.
    fn sleepers(&self, deep: bool) -> (usize, usize) {
        let tick = self.world.tick;
        let players = self.players.locals().filter(|(_, p)| p.mode != GameMode::Spectator);
        let (mut asleep, mut total) = (0, 0);
        for (_, player) in players {
            total += 1;
            asleep += usize::from(player.sleeping.is_some_and(|(_, since)| !deep || tick >= since + 100));
        }
        let share = self.level.rules.players_sleeping_percentage.min(100) as usize;
        (asleep, (total * share).div_ceil(100).max(1))
    }

    fn announce_sleepers(&mut self) {
        let (asleep, needed) = self.sleepers(false);
        let text = if asleep >= needed {
            Text::translate("sleep.skipping_night", Vec::new())
        } else {
            let count = |n: usize| Text::new(n.to_string());
            Text::translate("sleep.players_sleeping", vec![count(asleep), count(needed)])
        };
        self.broadcast(&packets::system_chat(&text, true));
    }

    pub fn tick_sleep(&mut self) {
        if self.players.iter().all(|(_, p)| p.sleeping.is_none()) {
            return;
        }
        let (asleep, needed) = self.sleepers(true);
        if asleep < needed || !self.level.rules.advance_time {
            return;
        }
        self.level.clock = (self.level.clock.div_euclid(DAY) + 1) * DAY;
        if self.level.rules.advance_weather && self.level.raining {
            (self.level.raining, self.level.thundering) = (false, false);
            self.level.weather_timer = 12_000 + self.rng.below(168_000) as i32;
        }
        for pid in self.players.local_ids() {
            let rested = self.players[pid].sleeping.is_some();
            self.wake(pid);
            if rested {
                self.cat_gifts(pid);
            }
        }
        self.broadcast(&self.time_packet());
    }

    /// Highest walkable place of a column, for example for `/tp` without a height.
    pub fn standing_height(&self, x: i32, z: i32) -> Option<i32> {
        self.world
            .is_loaded(ChunkPos::new(x >> 4, z >> 4))
            .then(|| self.world.surface(x, z))?
            .filter(|y| *y < self.world.dim.max_y())
    }
}
