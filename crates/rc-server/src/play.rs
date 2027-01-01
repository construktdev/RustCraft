//! What players do: moving, mining, building and using.

use rc_data::{GameData, state_flags};
use rc_protocol::{BlockPos, Text};
use rc_world::chunk::BlockEntity;
use rc_world::{ChunkPos, Dim, ItemStack};

use crate::blocks::{Cut, Pair, Placing, Usage, face_of, opposite, step};
use crate::effects::Effect;
use crate::entity::Kind;
use crate::inbound::{Act, Inbound};
use crate::inventory::{HOTBAR, OFFHAND};
use crate::motion::{Aabb, entry_face};
use crate::packets::{self, sound};
use crate::player::{Consuming, Digging, GameMode, Pose, WIDTH};
use crate::redstone::Part;
use crate::server::Server;
use crate::stats::{Criterion, Deed};
use crate::vibrations::frequency;
use crate::world::{Pid, TickKind, World};

/// Bonus on the reach because the server lags slightly behind the client
const REACH_TOLERANCE: f64 = 1.0;
/// A player moves at most this far with a single packet.
const MAX_STEP: f64 = 10.0;

impl Server {
    pub fn process_input(&mut self) {
        let mut inbox = Vec::new();
        for pid in self.players.ids() {
            let Some(player) = self.players.get(pid) else { continue };
            player.link.drain(&mut inbox);
            for packet in inbox.drain(..) {
                // A packet can remove its sender from the server.
                if self.players.get(pid).is_none() {
                    break;
                }
                self.beside(pid, |server| {
                    server.handle_packet(pid, packet);
                    // Circuits notice every single action, even several within a tick.
                    server.world.calm(&server.tables, &mut server.rng);
                });
            }
        }
    }

    fn handle_packet(&mut self, pid: Pid, packet: Inbound) {
        let tick = self.world.tick;
        let player = &mut self.players[pid];
        // A client sends these packets even when nobody is sitting in front of it.
        if !matches!(
            packet,
            Inbound::KeepAlive { .. } | Inbound::ChunkRate(_) | Inbound::Ping(_) | Inbound::Move { .. }
        ) {
            player.active = tick;
        }
        match packet {
            Inbound::KeepAlive { id, at } => {
                if let Some((expected, sent)) = player.keep_alive
                    && expected == id
                {
                    let ping = at.duration_since(sent).as_millis().min(60_000) as i32;
                    player.ping = if player.ping == 0 { ping } else { (player.ping * 3 + ping) / 4 };
                    player.keep_alive = None;
                }
            }
            Inbound::Ping(id) => player.out.send(packets::pong(id)),
            Inbound::ChunkRate(rate) => {
                let max = self.config.settings.performance.max_chunks_per_tick;
                player.view.acknowledged(rate, max.clamp(1.0, 500.0));
            }
            Inbound::Teleported(id) => {
                if player.teleport.is_some_and(|(expected, _)| expected == id) {
                    player.teleport = None;
                }
            }
            Inbound::Settings(settings) => {
                let hat = settings.skin_parts & 0x40;
                let changed = (settings.skin_parts, settings.left_handed)
                    != (player.settings.skin_parts, player.settings.left_handed);
                let hat_changed = hat != player.settings.skin_parts & 0x40;
                player.settings = settings;
                if changed {
                    let metadata = player.metadata();
                    self.tracker.emit_from(&mut self.players, pid, &metadata);
                }
                if hat_changed {
                    let mut packet = packets::info_update(0x80, 1);
                    rc_protocol::Write::uuid(&mut packet, self.players[pid].profile.id);
                    packet.push(u8::from(hat != 0));
                    self.broadcast(&packet);
                }
            }
            Inbound::Move { pos, look, ground } => self.handle_move(pid, pos, look, ground),
            Inbound::Input(keys) => {
                let sneaking = keys & 0x20 != 0;
                if sneaking && player.sleeping.is_some() {
                    self.wake(pid);
                }
                self.players[pid].sneaking = sneaking;
                self.players[pid].keys = keys;
                if sneaking {
                    self.get_off(pid);
                }
            }
            Inbound::Sprint(on) => player.sprinting = on && (player.food > 6 || !player.mode.mortal()),
            Inbound::LeaveBed => self.wake(pid),
            Inbound::Flying(on) => player.flying = on && player.mode.may_fly(),
            Inbound::GameMode(id) => {
                if player.level >= 2
                    && let Some(mode) = GameMode::from_id(id)
                {
                    self.set_mode(pid, mode);
                }
            }
            Inbound::Respawn => self.respawn(pid),
            Inbound::Chat(text) => self.chat(pid, &text),
            Inbound::Command(text) => self.run_player_command(pid, &text),
            Inbound::Complete { id, text } => self.complete(pid, id, &text),
            Inbound::Hotbar(slot) => {
                if let Some(slot) = usize::try_from(slot).ok().filter(|s| *s < 9)
                    && slot != player.held
                {
                    player.held = slot;
                    player.last_attack = tick;
                    self.stop_consuming(pid);
                }
            }
            // Everything else requires that the player is alive.
            _ if !player.alive() => self.refuse_dead(pid, &packet),
            Inbound::Attack(target) => self.attack(pid, target),
            Inbound::Interact { target, offhand, height } => self.interact(pid, target, offhand, height),
            Inbound::MoveVehicle { pos, yaw, pitch, ground } => self.move_vehicle(pid, pos, [yaw, pitch], ground),
            Inbound::Leap(force) => self.leap(pid, force),
            Inbound::Glide => self.spread_wings(pid),
            Inbound::Paddle(oars) => self.paddle(pid, oars),
            Inbound::MountWindow => self.open_mount(pid),
            Inbound::SelectTrade(index) => self.select_trade(pid, index),
            Inbound::Button { window, button } => self.press(pid, window, button),
            Inbound::Order { pos, command, mode, flags } => self.write_order(pid, pos, command, mode, flags),
            Inbound::CartOrder { entity, command, track } => self.write_cart_order(pid, entity, command, track),
            Inbound::SlotState { slot, window, open } => self.lock_slot(pid, window, slot, open),
            Inbound::Rename(name) => self.rename(pid, &name),
            Inbound::Beacon { primary, secondary } => self.set_beacon(pid, primary, secondary),
            Inbound::Book { slot, pages, title } => self.edit_book(pid, slot, &pages, title.as_deref()),
            Inbound::Swing => {
                player.last_attack = tick;
                let hand = player.hand(false);
                let spear = self.data.item(hand.id).spear.as_ref().filter(|_| !hand.is_empty());
                let packet = packets::swing(player.entity, false, spear.map(|spear| spear.swing));
                self.tracker.emit_from(&mut self.players, pid, &packet);
            }
            Inbound::Action { act, pos, sequence } => self.action(pid, act, pos, sequence),
            Inbound::UseOn { offhand, pos, face, cursor, sequence } => {
                self.acknowledge(pid, sequence);
                self.use_on(pid, offhand, pos, usize::from(face), cursor);
            }
            Inbound::Use { offhand, sequence, look } => {
                self.acknowledge(pid, sequence);
                // What is thrown flies to where the player looks right now.
                let player = &mut self.players[pid];
                (player.yaw, player.pitch) = (look[0].rem_euclid(360.0), look[1].clamp(-90.0, 90.0));
                self.use_item(pid, offhand);
            }
            Inbound::Click(click) => self.click(pid, &click),
            Inbound::CloseWindow => self.close_window(pid, false),
            Inbound::Creative { slot, item } => self.creative_slot(pid, slot, item),
            Inbound::PickBlock(pos) => self.pick_block(pid, pos),
            Inbound::Sign { pos, back, lines } => self.write_sign(pid, pos, back, lines),
        }
    }

    /// Confirms block actions for dead players too, otherwise the prediction would remain.
    fn refuse_dead(&mut self, pid: Pid, packet: &Inbound) {
        if let Inbound::Action { sequence, .. } | Inbound::UseOn { sequence, .. } | Inbound::Use { sequence, .. } =
            packet
        {
            self.acknowledge(pid, *sequence);
        }
    }

    fn acknowledge(&mut self, pid: Pid, sequence: i32) {
        let ack = &mut self.players[pid].ack;
        *ack = Some(ack.map_or(sequence, |old| old.max(sequence)));
    }

    // ---- Movement -----------------------------------------------------------------

    fn handle_move(&mut self, pid: Pid, pos: Option<[f64; 3]>, look: Option<[f32; 2]>, ground: bool) {
        let tick = self.world.tick;
        let player = &mut self.players[pid];
        if player.teleport.is_some() || !player.alive() {
            return;
        }
        if let Some([yaw, pitch]) = look {
            if (yaw, pitch) != (player.yaw, player.pitch) {
                player.active = tick;
            }
            player.yaw = yaw % 360.0;
            player.pitch = pitch.clamp(-90.0, 90.0);
        }
        if player.vehicle.is_some() {
            // The vehicle determines where its passengers are.
            return;
        }
        let from = player.pos;
        let to = pos.unwrap_or(from);
        if to.iter().any(|v| v.abs() > 3.0e7) {
            self.kick(pid, &Text::new("Invalid position"));
            return;
        }
        let delta: [f64; 3] = std::array::from_fn(|i| to[i] - from[i]);
        if player.sleeping.is_some() {
            if delta.iter().any(|d| d.abs() > 1.0) {
                self.set_back(pid);
            }
            return;
        }
        if delta == [0.0; 3] {
            player.ground = ground;
            self.fall(pid, 0.0, ground);
            return;
        }
        if player.mode == GameMode::Spectator {
            player.active = tick;
            player.pos = to;
            player.fall = 0.0;
            return;
        }
        player.active = tick;
        let across = delta[0].hypot(delta[2]);
        player.budget -= across;
        if across > MAX_STEP || delta[1].abs() > MAX_STEP * 4.0 || player.budget < 0.0 {
            info!("{} moved too quickly ({:.1}, {:.1}, {:.1})", player.name(), delta[0], delta[1], delta[2]);
            self.set_back(pid);
            return;
        }
        // Clients let pistons push them a little earlier or later than the server.
        let pushed = player.pushed > 0 && tick - player.pushed < 10 && delta.iter().all(|v| v.abs() < 1.5);
        if !pushed && !self.path_is_free(from, delta) {
            self.set_back(pid);
            return;
        }
        let player = &mut self.players[pid];
        player.pos = to;
        player.ground = ground;
        let distance = across as f32;
        let in_water = self.data.fluid[usize::from(self.world.block(player.block()))] == 1;
        if in_water {
            player.exhaust(0.01 * distance);
        } else if ground && player.sprinting {
            player.exhaust(0.1 * distance);
        }
        if delta[1] > 0.33 && !ground && player.airborne == 0 {
            player.exhaust(if player.sprinting { 0.2 } else { 0.05 });
            self.count(pid, Criterion::Custom("jump"), 1);
        }
        self.count_steps(pid, delta);
        if self.players[pid].soar.gliding > 0 {
            self.crash(pid, [delta[0], delta[2]]);
        }
        self.check_floating(pid, delta[1]);
        if self.is_alive(pid) {
            self.fall(pid, delta[1], ground);
        }
    }

    /// Could an honest client have taken this path?
    ///
    /// The flattest pose is used for checking. Whoever crawls or sneaks is therefore never stopped
    /// wrongly, and still nobody gets through walls.
    fn path_is_free(&self, from: [f64; 3], delta: [f64; 3]) -> bool {
        let mut body = Aabb::standing(from, WIDTH - 2e-3, Pose::Swimming.height());
        let moved = self.world.walk(body, delta, 0.6);
        // Even whoever approaches in tiny steps must not end up inside a block.
        body.min[1] += 1e-3;
        if self.world.enters(body, body.shifted(delta)) {
            return false;
        }
        let (dx, dz) = (delta[0] - moved[0], delta[2] - moved[2]);
        let low = (delta[1] - moved[1]).abs() > 0.5;
        if dx * dx + dz * dz <= 0.0625 && !low {
            return true;
        }
        // Whoever is already stuck may free themselves.
        self.world.collides(body)
    }

    /// Hovering without permission: in the air for a longer time without falling.
    fn check_floating(&mut self, pid: Pid, rise: f64) {
        let player = &mut self.players[pid];
        if player.ground {
            player.airborne = 0;
            return;
        }
        let lifted = player.effects.level("levitation") + player.effects.level("slow_falling") > 0;
        let lifted = lifted || player.soar.gliding > 0 || player.soar.spin.is_some();
        if player.mode.may_fly() || self.config.allow_flight || rise < -0.03125 || lifted {
            player.airborne = player.airborne.min(1);
            return;
        }
        let around = player.body().grown([0.0625, 0.0625, 0.0625]);
        let around = Aabb { min: [around.min[0], around.min[1] - 0.55, around.min[2]], max: around.max };
        if around.blocks().any(|pos| !self.data.is_air(self.world.block(pos))) || self.boat_at(around) {
            self.players[pid].airborne = 1;
            return;
        }
        let player = &mut self.players[pid];
        player.airborne += 1;
        if player.airborne > 80 {
            info!("{} was disconnected for flying", player.name());
            self.kick(pid, &Text::translate("multiplayer.disconnect.flying", Vec::new()));
        }
    }

    /// Tracks the fall height and settles the damage on landing.
    fn fall(&mut self, pid: Pid, rise: f64, ground: bool) {
        let tick = self.world.tick;
        let player = &mut self.players[pid];
        if player.flying
            || player.mode == GameMode::Spectator
            || player.effects.level("levitation") + player.effects.level("slow_falling") > 0
        {
            player.fall = 0.0;
            return;
        }
        let safe = player.affected("safe_fall_distance", 3.0);
        player.fall = (player.fall - rise.min(0.0)).max(0.0);
        // Whoever glides gently does not fall.
        if player.soar.gliding > 0 && rise > -0.5 {
            player.fall = player.fall.min(1.0);
        }
        let height = player.soar.depth(player.fall, player.pos[1], ground, tick);
        if player.fall <= 0.0 {
            return;
        }
        let pos = player.pos;
        let feet = self.world.block(player.block());
        let soft = self.data.fluid[usize::from(feet)] == 1
            || self.world.waterlogged(feet)
            || self.tables.of(self.data, feet).climbable
            || matches!(self.data.block(feet).short_name(), "cobweb" | "sweet_berry_bush" | "powder_snow");
        if soft {
            self.players[pid].fall = 0.0;
            return;
        }
        // The server only believes the client's claim if there really is ground.
        if !ground && player.fall <= safe {
            return;
        }
        let deep = player.fall > 0.5;
        let under = Aabb::standing([pos[0], pos[1] - 0.06, pos[2]], WIDTH, 0.1);
        if deep && !self.world.collides(under) {
            return;
        }
        self.players[pid].fall = 0.0;
        // In creative mode falls only count for the mace.
        if height <= safe || !self.players[pid].mode.mortal() {
            return;
        }
        let block = BlockPos::new(pos[0].floor() as i32, (pos[1] - 0.2).floor() as i32, pos[2].floor() as i32);
        let factor = match self.data.block(self.world.block(block)).short_name() {
            "hay_block" | "honey_block" => 0.2,
            "slime_block" => 0.0,
            name if name.ends_with("_bed") => 0.5,
            _ => 1.0,
        };
        let damage = ((height - safe) * factor).ceil() as f32;
        if damage > 0.0 && self.level.rules.fall_damage {
            let name = if damage > 4.0 { "entity.player.big_fall" } else { "entity.player.small_fall" };
            self.sound(name, sound::PLAYERS, pos, 1.0, 1.0);
            self.hurt(pid, "fall", damage, None);
        }
    }

    fn set_back(&mut self, pid: Pid) {
        let player = &self.players[pid];
        let (pos, yaw, pitch, fall) = (player.pos, player.yaw, player.pitch, player.fall);
        self.teleport(pid, pos, yaw, pitch);
        // A reset must not save anyone from the impact.
        self.players[pid].fall = fall;
    }

    /// Teleports a player. Until it is confirmed, their movements do not count.
    pub fn teleport(&mut self, pid: Pid, pos: [f64; 3], yaw: f32, pitch: f32) {
        self.unseat(pid);
        let tick = self.world.tick;
        let player = &mut self.players[pid];
        player.teleports = player.teleports.wrapping_add(1) & 0x3FFF_FFFF;
        player.teleport = Some((player.teleports, tick));
        (player.pos, player.yaw, player.pitch) = (pos, yaw, pitch);
        (player.fall, player.airborne) = (0.0, 0);
        player.budget = MAX_STEP;
        player.trail = [pos; 3];
        let packet = packets::position(player.teleports, pos, yaw, pitch);
        player.out.send(packet);
    }

    pub fn set_mode(&mut self, pid: Pid, mode: GameMode) {
        let player = &mut self.players[pid];
        if player.mode == mode {
            return;
        }
        player.mode = mode;
        player.flying = match mode {
            GameMode::Spectator => true,
            GameMode::Creative => player.flying,
            _ => false,
        };
        (player.fall, player.digging) = (0.0, None);
        let id = player.profile.id;
        player.out.send(packets::game_event(packets::game::MODE, mode as i32 as f32));
        let abilities = player.abilities();
        player.out.send(abilities);
        let mut packet = packets::info_update(4, 1);
        rc_protocol::Write::uuid(&mut packet, id);
        rc_protocol::Write::varint(&mut packet, mode as i32);
        self.broadcast(&packet);
        if mode == GameMode::Spectator {
            self.unseat(pid);
            self.close_window(pid, true);
        }
    }

    // ---- Mining ---------------------------------------------------------------------

    /// Is the block within reach and loaded?
    pub fn reaches(&self, pid: Pid, pos: BlockPos) -> bool {
        let player = &self.players[pid];
        let range = if player.mode == GameMode::Creative { 5.0 } else { 4.5 } + REACH_TOLERANCE;
        let corner = [f64::from(pos.x), f64::from(pos.y), f64::from(pos.z)];
        let cube = Aabb { min: corner, max: corner.map(|v| v + 1.0) };
        cube.distance(player.eyes()) <= range && self.world.is_loaded(ChunkPos::of(pos))
    }

    /// Is building allowed here?
    pub fn may_edit(&self, pid: Pid, pos: BlockPos) -> bool {
        let player = &self.players[pid];
        if !player.mode.may_build() || !self.world.dim.holds(pos.y) {
            return false;
        }
        let radius = self.config.spawn_protection;
        let spawn = self.level.spawn;
        let near = self.world.dim == Dim::Overworld && (pos.x - spawn.x).abs().max((pos.z - spawn.z).abs()) <= radius;
        // Without a single operator there would be nobody who could build there.
        !(radius > 0 && near && player.level == 0 && !self.access.read().ops.is_empty())
    }

    fn action(&mut self, pid: Pid, act: Act, pos: BlockPos, sequence: i32) {
        match act {
            Act::StartDigging | Act::FinishDigging => {
                self.acknowledge(pid, sequence);
                self.dig(pid, act == Act::FinishDigging, pos);
            }
            Act::AbortDigging => {
                self.acknowledge(pid, sequence);
                self.stop_digging(pid);
            }
            Act::ChangeFace => self.acknowledge(pid, sequence),
            Act::DropStack | Act::DropOne => {
                let held = HOTBAR + self.players[pid].held;
                let amount = if act == Act::DropStack { i32::MAX } else { 1 };
                let item = self.players[pid].items[held].split(amount);
                self.throw(pid, item);
            }
            Act::ReleaseItem => {
                self.release(pid);
                self.stop_consuming(pid);
            }
            Act::SwapHands => {
                let player = &mut self.players[pid];
                if player.mode != GameMode::Spectator {
                    player.items.swap(HOTBAR + player.held, OFFHAND);
                }
                self.stop_consuming(pid);
            }
            Act::Stab => self.stab(pid),
        }
    }

    fn dig(&mut self, pid: Pid, finish: bool, pos: BlockPos) {
        let tick = self.world.tick;
        if !self.reaches(pid, pos) || !self.may_edit(pid, pos) {
            self.stop_digging(pid);
            self.resend_block(pid, pos);
            return;
        }
        let state = self.world.block(pos);
        if self.data.is_air(state) {
            return;
        }
        if self.is_reserved(state) && !self.commands_blocks(pid) {
            self.stop_digging(pid);
            self.resend_block(pid, pos);
            return;
        }
        let speed = self.dig_speed(pid, state);
        if !finish {
            self.touch_part(pos, state);
            self.stop_digging(pid);
            if self.players[pid].mode != GameMode::Creative && self.tables.of(self.data, state).usage == Usage::Egg {
                self.startle_egg(pos);
                if self.world.block(pos) != state {
                    return;
                }
            }
            if self.players[pid].mode == GameMode::Creative || speed >= 1.0 {
                self.destroy(pid, pos);
            } else {
                self.players[pid].digging = Some(Digging { pos, start: tick, stage: 0, finished: false });
            }
            return;
        }
        let Some(digging) = self.players[pid].digging.filter(|d| d.pos == pos) else {
            self.resend_block(pid, pos);
            return;
        };
        let progress = speed * (tick - digging.start + 1) as f32;
        if progress >= 0.7 {
            self.stop_digging(pid);
            self.destroy(pid, pos);
        } else if let Some(digging) = &mut self.players[pid].digging {
            digging.finished = true;
        }
    }

    pub fn resend_block(&mut self, pid: Pid, pos: BlockPos) {
        if let Some(state) = self.world.get(pos) {
            self.players[pid].out.send(packets::block_update(pos, state));
        }
    }

    /// Progress per tick, 1 = mined instantly.
    fn dig_speed(&self, pid: Pid, state: u16) -> f32 {
        let hardness = self.data.hardness[usize::from(state)];
        if hardness < 0.0 {
            return 0.0;
        }
        let player = &self.players[pid];
        let tool = player.hand(false);
        let (mut speed, correct) = self.tool_against(tool, state);
        if speed > 1.0 {
            let efficiency = player.enchantment(tool, "efficiency");
            if efficiency > 0 {
                speed += (efficiency * efficiency + 1) as f32;
            }
        }
        if player.pose != Pose::Sleeping && self.eyes_in_water(pid) {
            let aqua = player.enchantment(&player.items[crate::inventory::ARMOR], "aqua_affinity") > 0;
            speed *= if aqua { 1.0 } else { 0.2 };
        }
        if !player.ground {
            speed /= 5.0;
        }
        if hardness == 0.0 {
            return 1.0;
        }
        if !player.effects.is_empty() {
            let haste = player.effects.level("haste").max(player.effects.level("conduit_power"));
            speed *= 1.0 + 0.2 * haste as f32;
            speed *= [1.0, 0.3, 0.09, 0.0027, 0.00081][player.effects.level("mining_fatigue").min(4) as usize];
        }
        speed / hardness / if correct { 30.0 } else { 100.0 }
    }

    /// Speed of a tool and whether it yields loot.
    fn tool_against(&self, tool: &ItemStack, state: u16) -> (f32, bool) {
        let block = self.data.block_of[usize::from(state)];
        let (speed, correct) = match &self.data.item(tool.id).tool {
            Some(rules) if !tool.is_empty() => rules.against(block),
            _ => (1.0, false),
        };
        (speed, correct || !self.data.has(state, state_flags::NEEDS_TOOL))
    }

    pub fn eyes_in_water(&self, pid: Pid) -> bool {
        let [x, y, z] = self.players[pid].eyes().map(|v| v.floor() as i32);
        let state = self.world.block(BlockPos::new(x, y, z));
        self.data.fluid[usize::from(state)] == 1 || self.world.waterlogged(state)
    }

    pub fn stop_digging(&mut self, pid: Pid) {
        if let Some(digging) = self.players[pid].digging.take() {
            let packet = packets::block_destruction(self.players[pid].entity, digging.pos, None);
            self.tracker.emit_from(&mut self.players, pid, &packet);
        }
    }

    pub fn tick_digging(&mut self, pid: Pid) {
        let Some(digging) = self.players[pid].digging else { return };
        let state = self.world.block(digging.pos);
        if self.data.is_air(state) || !self.reaches(pid, digging.pos) {
            self.stop_digging(pid);
            return;
        }
        let progress = self.dig_speed(pid, state) * (self.world.tick - digging.start + 1) as f32;
        if digging.finished && progress >= 1.0 {
            self.stop_digging(pid);
            self.destroy(pid, digging.pos);
            return;
        }
        let stage = (progress * 10.0).min(9.0) as u8;
        if stage != digging.stage {
            let packet = packets::block_destruction(self.players[pid].entity, digging.pos, Some(stage));
            self.tracker.emit_from(&mut self.players, pid, &packet);
            if let Some(digging) = &mut self.players[pid].digging {
                digging.stage = stage;
            }
        }
    }

    /// A player mines a block.
    pub fn destroy(&mut self, pid: Pid, pos: BlockPos) {
        let state = self.world.block(pos);
        let mut allowed = true;
        self.with_plugins(|plugin, server| allowed &= plugin.on_break(server, pid, pos, state));
        if !allowed || self.players.get(pid).is_none() {
            if self.players.get(pid).is_some() {
                self.resend_block(pid, pos);
            }
            return;
        }
        // The one mining already sees particles and sound through their own prediction.
        let effect = packets::level_event(2001, pos, i32::from(state));
        self.tracker.emit_from(&mut self.players, pid, &effect);
        if self.guarded(state) {
            self.enrage_piglins(pid, false);
        }
        let creative = self.players[pid].mode == GameMode::Creative;
        let tool = self.players[pid].hand(false).clone();
        let harvest = !creative && self.tool_against(&tool, state).1;
        match self.world.part(state) {
            // Shears cut a tripwire without setting it off.
            Part::Tripwire if self.data.item(tool.id).short_name() == "shears" => {
                self.world.set(pos, self.world.flagged(state, "disarmed", true));
            }
            Part::PistonHead if creative => {
                let base = step(pos, opposite(self.world.facing(state)));
                if self.world.part_at(base) == Part::Piston {
                    self.world.place(base, 0);
                }
            }
            _ => {}
        }
        let state = self.world.block(pos);
        self.world.vibrate_block(pos, frequency::DESTROY, true);
        if harvest {
            self.world.drop_loot(pos, state, &tool, &mut self.rng);
            self.ore_experience(pid, state, &tool);
        }
        if self.tables.of(self.data, state).usage == Usage::Hive {
            if creative {
                self.keep_hive(pos, state);
            } else if self.players[pid].enchantment(&tool, "silk_touch") == 0 {
                self.raid_hive(pid, pos);
            }
        }
        self.world.spill(pos);
        if creative {
            self.remove_partner(pos, state);
        }
        let melts = matches!(self.data.block(state).short_name(), "ice" | "frosted_ice")
            && !creative
            && self.players[pid].enchantment(&tool, "silk_touch") == 0
            && !self.world.dim.is_hot()
            && !self.data.is_air(self.world.block(pos.offset(0, -1, 0)));
        if melts {
            self.world.place(pos, self.data.known.water);
        } else {
            self.world.replace_with_fluid(pos, state);
        }
        if !creative {
            self.count(pid, Criterion::Deed(Deed::Mined, i32::from(self.data.block_of[usize::from(state)])), 1);
            let damage = self.data.item(tool.id).tool.as_ref().map_or(0, |t| t.damage_per_block);
            if self.data.hardness[usize::from(state)] > 0.0 {
                self.wear_hand(pid, false, damage);
            }
            self.players[pid].exhaust(0.005);
        }
    }

    /// Removes the second half without loot, otherwise it would drop in creative mode.
    fn remove_partner(&mut self, pos: BlockPos, state: u16) {
        let data = self.data;
        let other = match self.tables.of(data, state).pair {
            Pair::None => return,
            Pair::Bed => {
                let facing = face_of(data.prop(state, "facing").unwrap_or("north"));
                step(pos, if data.prop(state, "part") == Some("head") { opposite(facing) } else { facing })
            }
            _ if data.prop(state, "half") == Some("upper") => pos.offset(0, -1, 0),
            _ => pos.offset(0, 1, 0),
        };
        let partner = self.world.block(other);
        if data.block_of[usize::from(partner)] == data.block_of[usize::from(state)] {
            self.world.replace_with_fluid(other, partner);
        }
    }

    /// Experience from ores goes to the one mining without a detour through orbs.
    fn ore_experience(&mut self, pid: Pid, state: u16, tool: &ItemStack) {
        let (low, high) = match self.data.block(state).short_name().trim_start_matches("deepslate_") {
            "coal_ore" => (0, 2),
            "diamond_ore" | "emerald_ore" => (3, 7),
            "lapis_ore" | "nether_quartz_ore" => (2, 5),
            "redstone_ore" => (1, 5),
            "spawner" => (15, 43),
            _ => return,
        };
        if self.players[pid].enchantment(tool, "silk_touch") == 0 {
            let amount = low + self.rng.below(high - low + 1);
            self.give_experience(pid, amount as i32);
        }
    }

    /// Wears the held item. Unbreaking lowers the probability.
    pub fn wear_hand(&mut self, pid: Pid, offhand: bool, amount: i32) {
        let used = self.players[pid].hand(offhand).id;
        if amount > 0 && self.data.item(used).max_damage > 0 {
            self.count(pid, Criterion::Deed(Deed::Used, used), 1);
        }
        let player = &mut self.players[pid];
        if player.mode == GameMode::Creative {
            return;
        }
        let unbreaking = player.enchantment(player.hand(offhand), "unbreaking").max(0) as u32;
        let amount = (0..amount).filter(|_| self.rng.below(unbreaking + 1) == 0).count() as i32;
        let slot = if offhand { OFFHAND } else { HOTBAR + player.held };
        if player.items[slot].wear(self.data, amount) {
            // 47 and 48: breaking in the main hand and off hand
            let packet = packets::entity_event(player.entity, if offhand { 48 } else { 47 });
            if let Some(cell) = player.cell {
                self.tracker.emit(cell, &packet);
            }
            self.count(pid, Criterion::Deed(Deed::Broken, used), 1);
        }
    }

    // ---- Using ------------------------------------------------------------------------

    /// Uses up one piece in the hand, except in creative mode.
    pub fn consume(&mut self, pid: Pid, offhand: bool) {
        let used = self.players[pid].hand(offhand).id;
        self.count(pid, Criterion::Deed(Deed::Used, used), 1);
        let player = &mut self.players[pid];
        if player.mode != GameMode::Creative {
            player.hand_mut(offhand).split(1);
        }
    }

    /// Sound for others. The one acting hears it through their own prediction.
    fn sound_for_others(&mut self, pid: Pid, name: &str, pos: BlockPos, volume: f32, pitch: f32) {
        if let Some(id) = self.sound_id(name) {
            let at = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
            let packet = packets::sound(id, sound::BLOCKS, at, volume, pitch, self.rng.next_u64() as i64);
            self.tracker.emit_from(&mut self.players, pid, &packet);
        }
    }

    /// Like [`Self::sound_for_others`], without a player for everyone.
    pub fn click_sound(&mut self, by: Option<Pid>, name: &str, pos: BlockPos, volume: f32, pitch: f32) {
        match by {
            Some(pid) => self.sound_for_others(pid, name, pos, volume, pitch),
            None => {
                let at = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
                self.sound(name, sound::BLOCKS, at, volume, pitch);
            }
        }
    }

    fn use_on(&mut self, pid: Pid, offhand: bool, pos: BlockPos, face: usize, cursor: [f32; 3]) {
        if !self.players[pid].present() || !self.reaches(pid, pos) {
            return;
        }
        if cursor.iter().any(|c| !(-0.01..=1.01).contains(c)) {
            return;
        }
        let mut allowed = true;
        self.with_plugins(|plugin, server| allowed &= plugin.on_interact(server, pid, pos));
        if !allowed || self.players.get(pid).is_none() {
            return;
        }
        let player = &self.players[pid];
        let busy = !player.hand(false).is_empty() || !player.hand(true).is_empty();
        let block = self.world.block(pos);
        if !(player.sneaking && busy) && !offhand && self.use_block(pid, pos, face, cursor) {
            self.count_use(pid, block);
            return;
        }
        let item = self.players[pid].hand(offhand).clone();
        if !offhand && self.tie_to_fence(pid, pos) || item.is_empty() || self.note_banner(&item, pos) {
            return;
        }
        let player = &self.players[pid];
        let placing =
            Placing { clicked: pos, face, cursor, yaw: player.yaw, pitch: player.pitch, sneaking: player.sneaking };
        if !self.place_prop(pid, offhand, &item, &placing) && !self.tool_on_block(pid, offhand, &item, &placing) {
            self.place_block(pid, offhand, &item, &placing);
        }
    }

    /// Reaction of the clicked block. `false` if it does nothing.
    fn use_block(&mut self, pid: Pid, pos: BlockPos, face: usize, cursor: [f32; 3]) -> bool {
        let data = self.data;
        let state = self.world.block(pos);
        match self.tables.of(data, state).usage {
            Usage::None => return self.use_part(pid, pos, state, face, cursor),
            Usage::Toggle => self.toggle(Some(pid), pos, state),
            Usage::Lever => self.pull_lever(Some(pid), pos, state),
            Usage::Button if data.prop(state, "powered") != Some("true") => self.press_button(Some(pid), pos, state),
            Usage::Button => {}
            Usage::Crafting | Usage::Container | Usage::Furnace | Usage::EnderChest => self.open_block(pid, pos, state),
            Usage::Bed => self.sleep(pid, pos, state),
            Usage::Anchor => return self.use_anchor(pid, pos, state),
            Usage::Sign => {
                if self.may_edit(pid, pos) {
                    let back = self.behind_sign(pid, pos, state);
                    self.players[pid].out.send(packets::sign_editor(pos, back));
                }
            }
            Usage::Cake => {
                let player = &mut self.players[pid];
                if player.food >= 20 && player.mode.mortal() {
                    return false;
                }
                player.food = (player.food + 2).min(20);
                player.saturation = (player.saturation + 0.4).min(player.food as f32);
                let bites = data.prop(state, "bites").and_then(|b| b.parse::<i32>().ok()).unwrap_or(0) + 1;
                let next = if bites > 6 { 0 } else { data.with(state, "bites", &bites.to_string()) };
                self.world.place(pos, next);
            }
            Usage::Candle => {
                let empty = self.players[pid].hand(false).is_empty();
                if !empty || data.prop(state, "lit") != Some("true") {
                    return false;
                }
                self.world.place(pos, data.with(state, "lit", "false"));
                self.sound_for_others(pid, "block.candle.extinguish", pos, 1.0, 1.0);
            }
            Usage::Composter => return self.use_composter(pid, pos, state),
            Usage::Bell => self.ring(pos, state),
            Usage::Egg => self.startle_egg(pos),
            Usage::Bench(_) => self.open_block(pid, pos, state),
            Usage::Lectern => return self.use_lectern(pid, pos, state),
            Usage::Cauldron => return self.use_cauldron(pid, pos, state),
            Usage::Campfire => return self.use_campfire(pid, pos),
            Usage::Pot => return self.use_pot(pid, pos, state),
            Usage::Hive => return self.harvest_hive(pid, pos),
        }
        true
    }

    /// Fills the composter level by level, at the very top there is bone meal.
    fn use_composter(&mut self, pid: Pid, pos: BlockPos, state: u16) -> bool {
        let data = self.data;
        let level = data.prop(state, "level").and_then(|l| l.parse::<i32>().ok()).unwrap_or(0);
        if level == 8 {
            self.world.place(pos, data.with(state, "level", "0"));
            self.drop_at(pos.offset(0, 1, 0), ItemStack::new(data.item_id("bone_meal").unwrap_or(0), 1));
            let center = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
            self.sound("block.composter.empty", sound::BLOCKS, center, 1.0, 1.0);
            return true;
        }
        let chance = data.item(self.players[pid].hand(false).id).compost;
        if chance <= 0.0 {
            return false;
        }
        // At level 7 the content is just maturing.
        if level < 7 {
            let raised = level == 0 || self.rng.f32() < chance;
            if raised {
                self.world.place(pos, data.with(state, "level", &(level + 1).to_string()));
                if level == 6 {
                    self.world.schedule(pos, 20, TickKind::Block);
                }
            }
            self.tracker.emit(ChunkPos::of(pos), &packets::level_event(1500, pos, i32::from(raised)));
            self.consume(pid, false);
        }
        true
    }

    /// Is the player standing behind the shield?
    fn behind_sign(&self, pid: Pid, pos: BlockPos, state: u16) -> bool {
        let data = self.data;
        let angle = match data.prop(state, "rotation").and_then(|r| r.parse::<f64>().ok()) {
            Some(rotation) => rotation * 22.5,
            None => match data.prop(state, "facing") {
                Some("north") => 180.0,
                Some("west") => 90.0,
                Some("east") => 270.0,
                _ => 0.0,
            },
        };
        let [x, _, z] = self.players[pid].pos;
        let (dx, dz) = (x - f64::from(pos.x) - 0.5, z - f64::from(pos.z) - 0.5);
        let front = [-f64::to_radians(angle).sin(), f64::to_radians(angle).cos()];
        dx * front[0] + dz * front[1] < 0.0
    }

    pub fn pull_lever(&mut self, by: Option<Pid>, pos: BlockPos, state: u16) {
        let on = self.data.prop(state, "powered") != Some("true");
        self.world.place(pos, self.data.with(state, "powered", if on { "true" } else { "false" }));
        self.click_sound(by, "block.lever.click", pos, 0.3, if on { 0.6 } else { 0.5 });
        self.world.vibrate_block(pos, if on { frequency::OPEN } else { frequency::CLOSE }, by.is_some());
    }

    pub fn press_button(&mut self, by: Option<Pid>, pos: BlockPos, state: u16) {
        let stone = self.data.block(state).short_name().contains("stone");
        self.world.place(pos, self.data.with(state, "powered", "true"));
        self.world.schedule(pos, if stone { 20 } else { 30 }, TickKind::Block);
        let name = self.data.block(state).short_name();
        let kind = if stone { "stone_".into() } else { crate::machines::wood_sound(name) };
        self.click_sound(by, &format!("block.{kind}button.click_on"), pos, 0.3, 0.6);
        self.world.vibrate_block(pos, frequency::OPEN, by.is_some());
    }

    /// Opens or closes doors, trapdoors and gates. Without a player it was the wind.
    pub fn toggle(&mut self, by: Option<Pid>, pos: BlockPos, state: u16) {
        let data = self.data;
        let name = data.block(state).short_name();
        let open = data.prop(state, "open") != Some("true");
        let mut next = data.with(state, "open", if open { "true" } else { "false" });
        let kind = if name.ends_with("fence_gate") {
            // Gates swing away from the player.
            if open
                && let Some(look) = by.map(|pid| crate::blocks::horizontal(self.players[pid].yaw))
                && data.prop(state, "facing") == Some(crate::blocks::FACES[opposite(look)])
            {
                next = data.with(next, "facing", crate::blocks::FACES[look]);
            }
            "fence_gate"
        } else if name.ends_with("trapdoor") {
            "trapdoor"
        } else {
            "door"
        };
        self.world.place(pos, next);
        if self.tables.of(data, state).pair == Pair::Door {
            let other = pos.offset(0, if data.prop(state, "half") == Some("upper") { -1 } else { 1 }, 0);
            let partner = self.world.block(other);
            if data.block_of[usize::from(partner)] == data.block_of[usize::from(state)] {
                self.world.place(other, data.with(partner, "open", if open { "true" } else { "false" }));
            }
        }
        let wood = match name {
            n if n.starts_with("cherry") => "cherry_wood_",
            n if n.starts_with("bamboo") => "bamboo_wood_",
            n if n.starts_with("crimson") || n.starts_with("warped") => "nether_wood_",
            n if n.contains("copper") => "copper_",
            _ if kind == "fence_gate" => "",
            _ => "wooden_",
        };
        let action = if open { "open" } else { "close" };
        self.click_sound(by, &format!("block.{wood}{kind}.{action}"), pos, 1.0, 1.0);
        self.world.vibrate_block(pos, if open { frequency::OPEN } else { frequency::CLOSE }, by.is_some());
    }

    /// A player transforms a block. The others see the effect, their own client shows it by itself.
    fn transform(&mut self, pid: Pid, pos: BlockPos, block: u16, event: Option<i32>) {
        for pos in self.world.transform(pos, block) {
            if let Some(event) = event {
                self.tracker.emit_from(&mut self.players, pid, &packets::level_event(event, pos, 0));
            }
        }
    }

    /// Tools and items with their own effect on blocks.
    fn tool_on_block(&mut self, pid: Pid, offhand: bool, item: &ItemStack, placing: &Placing) -> bool {
        let data = self.data;
        let name = data.item(item.id).short_name();
        let pos = placing.clicked;
        let state = self.world.block(pos);
        let block = data.block_of[usize::from(state)];
        let above = pos.offset(0, 1, 0);
        let open_above = placing.face != 0 && data.is_air(self.world.block(above));
        if name.ends_with("_hoe") || name.ends_with("_shovel") || name.ends_with("_axe") {
            if !self.may_edit(pid, pos) {
                return true;
            }
            let clicked = data.block(state).short_name();
            let dirt = data.block_id("dirt").map_or(0, |b| data.blocks[usize::from(b)].default_state);
            if name.ends_with("_axe") {
                let Some((next, cut)) = self.tables.cuts[usize::from(block)] else { return false };
                let (sound, event) = match cut {
                    Cut::Strip => ("item.axe.strip", None),
                    Cut::Scrape => ("item.axe.scrape", Some(3005)),
                    Cut::Unwax => ("item.axe.wax_off", Some(3004)),
                };
                self.transform(pid, pos, next, event);
                self.sound_for_others(pid, sound, pos, 1.0, 1.0);
                self.wear_hand(pid, offhand, 1);
                return true;
            }
            if name.ends_with("_shovel")
                && placing.face != 0
                && self.tables.of(data, state).usage == Usage::Campfire
                && data.prop(state, "lit") == Some("true")
            {
                self.world.douse(pos, state);
                self.wear_hand(pid, offhand, 1);
                return true;
            }
            let (next, sound) = if name.ends_with("_shovel") {
                if !open_above || !self.tables.path_from.contains(block) {
                    return false;
                }
                (data.known.dirt_path, "item.shovel.flatten")
            } else if open_above && self.tables.farmland_from.contains(block) {
                (data.known.farmland, "item.hoe.till")
            } else if clicked == "rooted_dirt" || clicked == "coarse_dirt" && open_above {
                (dirt, "item.hoe.till")
            } else {
                return false;
            };
            self.world.place(pos, next);
            if clicked == "rooted_dirt" {
                let roots = ItemStack::new(data.item_id("hanging_roots").unwrap_or(0), 1);
                self.drop_at(step(pos, placing.face), roots);
            }
            self.sound_for_others(pid, sound, pos, 1.0, 1.0);
            self.wear_hand(pid, offhand, 1);
            return true;
        }
        if let Some(species) = name.strip_suffix("_spawn_egg").and_then(crate::species::by_name) {
            let at = if data.collision(state).is_empty() { pos } else { step(pos, placing.face) };
            if self.may_edit(pid, pos) && self.is_spawner(pos) {
                self.imprint_spawner(pos, species);
                self.consume(pid, offhand);
            } else if self.may_edit(pid, at) {
                let at = [f64::from(at.x) + 0.5, f64::from(at.y), f64::from(at.z) + 0.5];
                self.spawn_mob(species, at, |_| {});
                self.consume(pid, offhand);
            }
            return true;
        }
        match name {
            "ender_eye" => return self.insert_eye(pid, offhand, pos),
            "firework_rocket" => {
                let away = step(BlockPos::new(0, 0, 0), placing.face);
                let away = [away.x, away.y, away.z].map(|v| f64::from(v) * 0.15);
                let corner = [pos.x, pos.y, pos.z].map(f64::from);
                let spot = std::array::from_fn(|i| corner[i] + f64::from(placing.cursor[i]) + away[i]);
                self.ignite_rocket(pid, offhand, Some(spot));
                true
            }
            "honeycomb" => {
                let Some(next) = self.tables.waxed[usize::from(block)] else { return false };
                if self.may_edit(pid, pos) {
                    self.transform(pid, pos, next, Some(3003));
                    self.consume(pid, offhand);
                }
                true
            }
            "bone_meal" => {
                if self.may_edit(pid, pos) && self.world.fertilize(&self.tables, pos, &mut self.rng) {
                    self.consume(pid, offhand);
                    self.tracker.emit(ChunkPos::of(pos), &packets::level_event(1505, pos, 15));
                    return true;
                }
                false
            }
            "flint_and_steel" | "fire_charge" => {
                if !self.may_edit(pid, pos) {
                    return true;
                }
                let target = step(pos, placing.face);
                if data.block(state).short_name() == "tnt" {
                    self.world.place(pos, 0);
                    let owner = self.players[pid].name().to_owned();
                    self.ignite_tnt(pos, 80, Some(owner));
                } else if data.prop(state, "lit") == Some("false") && data.prop(state, "waterlogged") != Some("true") {
                    self.world.place(pos, data.with(state, "lit", "true"));
                } else if !self.world.kindle(&self.tables, target) {
                    return false;
                }
                if name == "fire_charge" {
                    self.consume(pid, offhand);
                    self.sound_for_others(pid, "item.firecharge.use", pos, 1.0, 1.0);
                } else {
                    self.wear_hand(pid, offhand, 1);
                    self.sound_for_others(pid, "item.flintandsteel.use", pos, 1.0, 1.0);
                }
                true
            }
            _ => false,
        }
    }

    pub fn ignite_tnt(&mut self, pos: BlockPos, fuse: i32, owner: Option<String>) {
        if !self.level.rules.tnt_explodes {
            return;
        }
        let at = [f64::from(pos.x) + 0.5, f64::from(pos.y), f64::from(pos.z) + 0.5];
        let angle = self.rng.f64() * std::f64::consts::TAU;
        let velocity = [-angle.sin() * 0.02, 0.2, -angle.cos() * 0.02];
        self.spawn(Kind::Tnt { fuse, owner }, at, velocity);
        self.sound("entity.tnt.primed", sound::BLOCKS, at, 1.0, 1.0);
    }

    fn place_block(&mut self, pid: Pid, offhand: bool, item: &ItemStack, placing: &Placing) {
        let data = self.data;
        let Some(block) = data.item(item.id).block else { return };
        let wall = data.item(item.id).wall_block;
        let parts = self.world.placement(&self.tables, block, wall, placing);
        let refused = |server: &mut Self| {
            server.resend_block(pid, placing.clicked);
            server.resend_block(pid, step(placing.clicked, placing.face));
        };
        let Some(parts) = parts.filter(|parts| parts.iter().all(|(pos, _)| self.may_edit(pid, *pos))) else {
            refused(self);
            return;
        };
        if parts.iter().any(|(pos, state)| self.occupied(*pos, *state))
            || self.is_reserved(parts[0].1) && !self.commands_blocks(pid)
        {
            refused(self);
            return;
        }
        let (pos, state) = parts[0];
        let mut allowed = true;
        self.with_plugins(|plugin, server| allowed &= plugin.on_place(server, pid, pos, state));
        if !allowed || self.players.get(pid).is_none() {
            if self.players.get(pid).is_some() {
                refused(self);
            }
            return;
        }
        for (pos, state) in &parts {
            self.world.place(*pos, *state);
        }
        if let Some(entity) = BlockEntity::from_item(data.block(state).short_name(), item) {
            self.world.set_entity(pos, entity);
        }
        if let Some(honey) = item.block_prop("honey_level") {
            self.world.set(pos, data.with(state, "honey_level", &honey));
        }
        self.world.join_rails(pos);
        self.world.vibrate_block(pos, frequency::PLACE, true);
        self.awaken(pos);
        // The second half of a chest has to adapt.
        if let Some(partner) = self.world.chest_partner(pos) {
            let other = self.world.block(partner);
            let kind = if data.prop(state, "type") == Some("right") { "left" } else { "right" };
            self.world.set(partner, data.with(other, "type", kind));
        }
        let placed = data.block(state);
        if placed.short_name().ends_with("concrete_powder")
            && crate::world::around(pos).iter().any(|p| data.fluid[usize::from(self.world.block(*p))] == 1)
        {
            let hard = self.harden_powder(state);
            self.world.place(pos, hard);
        }
        let at = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
        let seed = self.rng.next_u64() as i64;
        let packet = packets::sound(
            placed.sound_place,
            sound::BLOCKS,
            at,
            (placed.sound_volume + 1.0) / 2.0,
            placed.sound_pitch * 0.8,
            seed,
        );
        self.tracker.emit_from(&mut self.players, pid, &packet);
        self.consume(pid, offhand);
        if self.tables.of(data, state).usage == Usage::Sign {
            self.players[pid].out.send(packets::block_update(pos, state));
            self.players[pid].out.send(packets::sign_editor(pos, false));
        }
    }

    /// Is someone standing where the block should go?
    pub fn occupied(&self, pos: BlockPos, state: u16) -> bool {
        let corner = [f64::from(pos.x), f64::from(pos.y), f64::from(pos.z)];
        let boxes: Vec<Aabb> = self
            .data
            .collision(state)
            .iter()
            .map(|b| Aabb {
                min: std::array::from_fn(|i| corner[i] + f64::from(b[i])),
                max: std::array::from_fn(|i| corner[i] + f64::from(b[i + 3])),
            })
            .collect();
        if boxes.is_empty() {
            return false;
        }
        let center = ChunkPos::of(pos);
        crate::view::square(center, 1).any(|cell| {
            self.tracker.players(cell).iter().any(|pid| {
                let body = self.players[*pid].body();
                self.players[*pid].present() && boxes.iter().any(|b| b.touches(&body))
            })
        }) || boxes.iter().any(|b| !self.mobs_near(*b).is_empty())
    }

    fn write_sign(&mut self, pid: Pid, pos: BlockPos, back: bool, lines: [String; 4]) {
        if !self.reaches(pid, pos) || !self.may_edit(pid, pos) {
            return;
        }
        let clean =
            lines.map(|line| line.chars().filter(|c| !c.is_control() && *c != '§').take(80).collect::<String>());
        if let Some(BlockEntity::Sign(sign)) = self.world.entity_mut(pos) {
            if back {
                sign.back = clean;
            } else {
                sign.front = clean;
            }
            self.world.touch_entity(pos);
        }
    }

    // ---- Items without a block ----------------------------------------------------------

    fn use_item(&mut self, pid: Pid, offhand: bool) {
        if !self.players[pid].present() {
            return;
        }
        let data = self.data;
        let tick = self.world.tick;
        let item = self.players[pid].hand(offhand).clone();
        let info = data.item(item.id);
        let name = info.short_name();
        if name == "bucket" || name == "water_bucket" || name == "lava_bucket" {
            self.use_bucket(pid, offhand, name);
            return;
        }
        if name == "glass_bottle" {
            self.fill_bottle(pid, offhand);
            return;
        }
        if name == "map" {
            self.unfold_map(pid, offhand);
            return;
        }
        let player = &mut self.players[pid];
        if name == "written_book" {
            player.out.send(packets::open_book(offhand));
            return;
        }
        player.cooldowns.retain(|(_, until)| *until > tick);
        if player.cooldowns.iter().any(|(id, _)| *id == item.id) {
            return;
        }
        if name == "shield" {
            player.blocking = Some((tick, offhand));
            self.show_consuming(pid);
            return;
        }
        if name == "bow" {
            if player.mode == GameMode::Creative || self.ammunition(pid, false).is_some() {
                self.players[pid].drawing = Some((tick, offhand));
                self.show_consuming(pid);
            }
            return;
        }
        match name {
            "crossbow" => return self.use_crossbow(pid, offhand),
            "trident" => return self.raise_trident(pid, offhand),
            _ if info.spear.is_some() => return self.lower_spear(pid, offhand),
            "firework_rocket" => return self.ignite_rocket(pid, offhand, None),
            "fishing_rod" => return self.use_rod(pid, offhand),
            "ender_eye" => return self.throw_eye(pid, offhand),
            _ if crate::boats::is_boat(name) => return self.launch_boat(pid, offhand, name),
            _ => {}
        }
        if info.consume_seconds > 0.0 {
            let hungry = player.food < 20 || !player.mode.mortal();
            if hungry || info.food.as_ref().is_none_or(|food| food.always) {
                let ticks = (info.consume_seconds.max(0.05) * 20.0) as u64;
                player.consuming = Some(Consuming { offhand, until: tick + ticks });
                self.show_consuming(pid);
            }
            return;
        }
        if self.spur(pid, offhand, name) {
            return;
        }
        if self.throw_item(pid, offhand, name) {
            self.start_cooldown(pid, item.id);
            return;
        }
        let player = &mut self.players[pid];
        if let Some(slot) =
            info.equip.as_deref().and_then(|e| ["head", "chest", "legs", "feet"].iter().position(|n| *n == e))
        {
            let slot = crate::inventory::ARMOR + slot;
            let hand = if offhand { OFFHAND } else { HOTBAR + player.held };
            if item.count == 1 && !player.items[slot].matches(&item) {
                player.items.swap(slot, hand);
                let pos = player.pos;
                self.sound("item.armor.equip_generic", sound::PLAYERS, pos, 1.0, 1.0);
            }
        }
    }

    /// Puts an item on cooldown for the time its kind specifies.
    fn start_cooldown(&mut self, pid: Pid, id: i32) {
        let info = self.data.item(id);
        if info.cooldown > 0 {
            let player = &mut self.players[pid];
            player.cooldowns.push((id, self.world.tick + u64::from(info.cooldown)));
            player.out.send(packets::cooldown(&info.name, info.cooldown));
        }
    }

    /// Shows others the eating motion.
    pub fn show_consuming(&mut self, pid: Pid) {
        let player = &self.players[pid];
        let packet = packets::Meta::new(player.entity).byte(8, player.hand_flags()).finish();
        self.tracker.emit_from(&mut self.players, pid, &packet);
    }

    pub fn stop_consuming(&mut self, pid: Pid) {
        let player = &mut self.players[pid];
        if player.consuming.take().is_some() | player.blocking.take().is_some() | player.drawing.take().is_some() {
            self.show_consuming(pid);
        }
    }

    pub fn tick_consuming(&mut self, pid: Pid) {
        self.tick_crossbow(pid);
        let tick = self.world.tick;
        let Some(consuming) = self.players[pid].consuming else { return };
        let item = self.players[pid].hand(consuming.offhand).clone();
        let info = self.data.item(item.id);
        if info.consume_seconds <= 0.0 {
            self.stop_consuming(pid);
            return;
        }
        if tick < consuming.until {
            if (consuming.until - tick).is_multiple_of(4) {
                let pos = self.players[pid].pos;
                if let Some(id) = self.sound_id(info.consume_sound.as_deref().unwrap_or("entity.generic.eat")) {
                    let packet = packets::sound(id, sound::PLAYERS, pos, 0.5, 1.0, self.rng.next_u64() as i64);
                    self.tracker.emit_from(&mut self.players, pid, &packet);
                }
            }
            return;
        }
        self.world.vibrate(self.players[pid].pos, frequency::EAT, true);
        let player = &mut self.players[pid];
        if let Some(food) = &info.food {
            player.food = (player.food + food.nutrition).min(20);
            player.saturation = (player.saturation + food.saturation).min(player.food as f32);
        }
        // 9 = finished using, only then does the client end the motion.
        player.out.send(packets::entity_event(player.entity, 9));
        let pos = player.pos;
        self.consume(pid, consuming.offhand);
        if info.remainder > 0 && self.players[pid].mode != GameMode::Creative {
            let mut rest = ItemStack::new(info.remainder, 1);
            let hand = self.players[pid].hand_mut(consuming.offhand);
            if hand.is_empty() {
                *hand = rest;
            } else if !self.players[pid].collect(&mut rest) {
                self.throw(pid, rest);
            }
        }
        if info.food.is_some() {
            self.sound("entity.player.burp", sound::PLAYERS, pos, 0.5, 1.0);
        }
        self.start_cooldown(pid, item.id);
        self.stop_consuming(pid);
        self.apply_consumed(pid, &info.consumed, item.potion());
        for dose in item.stew() {
            self.add_effect(pid, Effect::new(dose), 1.0, None);
        }
        if info.short_name() == "ominous_bottle"
            && let Some(omen) = self.data.effect_id("bad_omen")
        {
            self.add_effect(pid, Effect::new((omen, 120_000, item.omen() as u8)), 1.0, None);
            self.sound("item.ominous_bottle.dispose", sound::PLAYERS, pos, 1.0, 1.0);
        }
    }

    fn use_bucket(&mut self, pid: Pid, offhand: bool, name: &str) {
        let data = self.data;
        let player = &self.players[pid];
        let range = if player.mode == GameMode::Creative { 5.0 } else { 4.5 };
        let aim = if name == "bucket" { Aim::Fluids } else { Aim::Blocks };
        let Some(hit) = self.world.raycast(player.eyes(), player.direction(), range, aim) else { return };
        let (pos, face) = (hit.pos, hit.face);
        let state = self.world.block(pos);
        let result = if name == "bucket" {
            let kind = data.fluid[usize::from(state)];
            let source = data.has(state, state_flags::FLUID_SOURCE);
            let wet = self.world.waterlogged(state);
            if !(wet || source && kind != 0) || !self.may_edit(pid, pos) {
                self.resend_block(pid, pos);
                return;
            }
            let next = if wet { data.with(state, "waterlogged", "false") } else { 0 };
            self.world.place(pos, next);
            if kind == 2 { "lava_bucket" } else { "water_bucket" }
        } else {
            let water = name == "water_bucket";
            let traits = self.tables.of(data, state);
            let soaks = water && traits.waterloggable && !self.world.waterlogged(state);
            let replaceable = data.has(state, state_flags::REPLACEABLE | state_flags::AIR);
            let target = if soaks || replaceable { pos } else { step(pos, face) };
            let there = self.world.block(target);
            if !self.may_edit(pid, target) {
                self.resend_block(pid, target);
                return;
            }
            if water && self.world.dim.is_hot() {
                self.world.pour(target, data.known.water);
                self.resend_block(pid, target);
            } else if soaks {
                self.world.place(target, data.with(state, "waterlogged", "true"));
            } else if data.has(there, state_flags::REPLACEABLE | state_flags::AIR) {
                self.world.place(target, if water { data.known.water } else { data.known.lava });
            } else {
                self.resend_block(pid, target);
                return;
            }
            "bucket"
        };
        let sound = match (name, result) {
            ("bucket", "lava_bucket") => "item.bucket.fill_lava",
            ("bucket", _) => "item.bucket.fill",
            ("lava_bucket", _) => "item.bucket.empty_lava",
            _ => "item.bucket.empty",
        };
        self.sound_for_others(pid, sound, pos, 1.0, 1.0);
        self.world.vibrate_block(pos, if name == "bucket" { frequency::DESTROY } else { frequency::PLACE }, true);
        self.exchange(pid, offhand, ItemStack::new(data.item_id(result).unwrap_or(0), 1));
    }

    /// Middle mouse button: brings the block into the hand.
    fn pick_block(&mut self, pid: Pid, pos: BlockPos) {
        if !self.reaches(pid, pos) {
            return;
        }
        let state = self.world.block(pos);
        // From a flower pot, one picks what grows in it.
        let plant = self.tables.plant_in(self.data.block_of[usize::from(state)]);
        let item = plant.map_or(self.data.block(state).item, |plant| self.data.blocks[usize::from(plant)].item);
        if item <= 0 {
            return;
        }
        let player = &mut self.players[pid];
        let hotbar = HOTBAR..HOTBAR + 9;
        if let Some(slot) = hotbar.clone().find(|s| player.items[*s].id == item) {
            player.held = slot - HOTBAR;
        } else {
            let source = (crate::inventory::MAIN..HOTBAR).find(|s| player.items[*s].id == item);
            if source.is_none() && player.mode != GameMode::Creative {
                return;
            }
            // Free slot in the hotbar, otherwise the one currently held.
            let target = hotbar.clone().find(|s| player.items[*s].is_empty()).unwrap_or(HOTBAR + player.held);
            match source {
                Some(source) => player.items.swap(source, target),
                None => {
                    let mut old = std::mem::replace(&mut player.items[target], ItemStack::new(item, 1));
                    player.collect(&mut old);
                }
            }
            player.held = target - HOTBAR;
        }
        let packet = packets::held_slot(player.held);
        player.out.send(packet);
    }
}

/// What a ray pays attention to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aim {
    /// Everything that can be clicked
    Blocks,
    /// Fluid sources as well
    Fluids,
    /// Only what is also in the way of bodies
    Solid,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub pos: BlockPos,
    pub face: usize,
    pub distance: f64,
}

impl World {
    /// First block on a line. `direction` has length 1.
    pub fn raycast(&self, from: [f64; 3], direction: [f64; 3], range: f64, aim: Aim) -> Option<Hit> {
        let mut cell = from.map(|v| v.floor() as i32);
        let step: [i32; 3] = direction.map(|d| if d > 0.0 { 1 } else { -1 });
        let delta = direction.map(|d| if d.abs() < 1e-9 { f64::INFINITY } else { (1.0 / d).abs() });
        let mut next: [f64; 3] = std::array::from_fn(|i| {
            let edge = f64::from(cell[i]) + if step[i] > 0 { 1.0 } else { 0.0 };
            if delta[i].is_infinite() { f64::INFINITY } else { (edge - from[i]) / direction[i] }
        });
        let mut entry = Hit { pos: BlockPos::new(cell[0], cell[1], cell[2]), face: 1, distance: 0.0 };
        loop {
            let state = self.get(entry.pos)?;
            if let Some(hit) = self.hit(state, entry, from, direction, range, aim) {
                return Some(hit);
            }
            let axis = (0..3).min_by(|a, b| next[*a].total_cmp(&next[*b]))?;
            if next[axis] > range {
                return None;
            }
            cell[axis] += step[axis];
            entry = Hit {
                pos: BlockPos::new(cell[0], cell[1], cell[2]),
                face: entry_face(axis, step[axis] > 0),
                distance: next[axis],
            };
            next[axis] += delta[axis];
        }
    }

    /// Does the ray hit the block in this cell? `entry` is where it enters the cell.
    fn hit(&self, state: u16, entry: Hit, from: [f64; 3], direction: [f64; 3], range: f64, aim: Aim) -> Option<Hit> {
        let data: &GameData = self.data;
        if data.is_air(state) {
            return None;
        }
        let boxes = data.collision(state);
        if data.fluid[usize::from(state)] != 0 && boxes.is_empty() {
            return (aim == Aim::Fluids && data.has(state, state_flags::FLUID_SOURCE)).then_some(entry);
        }
        if boxes.is_empty() {
            return (aim != Aim::Solid).then_some(entry);
        }
        let corner = [f64::from(entry.pos.x), f64::from(entry.pos.y), f64::from(entry.pos.z)];
        boxes
            .iter()
            .filter_map(|shape| {
                let shape = Aabb {
                    min: std::array::from_fn(|i| corner[i] + f64::from(shape[i])),
                    max: std::array::from_fn(|i| corner[i] + f64::from(shape[i + 3])),
                };
                let (distance, face) = shape.ray(from, direction, range)?;
                Some(Hit { distance, face: face.unwrap_or(entry.face), ..entry })
            })
            .min_by(|a, b| a.distance.total_cmp(&b.distance))
    }
}
