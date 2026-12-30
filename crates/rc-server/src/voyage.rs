//! Ways into the End, through it and back: eyes of ender, end portals and gateways.

use rc_data::{Rng, state_flags};
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::chunk::BlockEntity;
use rc_world::worldgen::{gateway, island};
use rc_world::{ChunkPos, Dim, ItemStack};

use crate::boss::Bolt;
use crate::entity::{Entity, Kind};
use crate::missiles::Missile;
use crate::mobs::{block_at, distance};
use crate::motion::Aabb;
use crate::packets::{self, game, sound};
use crate::play::Aim;
use crate::server::Server;
use crate::species;
use crate::world::{Pid, World};

/// Where everyone from the other dimensions arrives in the End
const ARRIVAL: BlockPos = BlockPos::new(100, 49, 0);
/// Ticks for which a gateway rests after every passage
const PAUSE: i32 = 40;
/// Ticks between two flashes of an unused gateway
const FLASH: i64 = 2400;
/// Ticks for which a new gateway shines into the sky
const DAWN: i64 = 200;
/// How far from the center gateways lead
const FAR: f64 = 1024.0;
/// Distance from which on the End is prepared for someone approaching a portal
const NEAR: f64 = 24.0;
/// Ticks an eye of ender flies
const FLIGHT: u32 = 80;

/// A loaded end portal or gateway block
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rift {
    pub gateway: bool,
    age: i64,
    rest: i32,
}

impl Rift {
    pub fn of(block: &str) -> Option<Self> {
        let gateway = match block {
            "end_portal" => false,
            "end_gateway" => true,
            _ => return None,
        };
        Some(Self { gateway, age: 0, rest: 0 })
    }
}

/// The exit a gateway remembers, and whether it leads exactly there
fn exit_of(entity: Option<&BlockEntity>) -> Option<(BlockPos, bool)> {
    let Some(BlockEntity::Other(tag)) = entity else { return None };
    let Some(Nbt::IntArray(pos)) = tag.get("exit_portal") else { return None };
    let [x, y, z] = pos[..] else { return None };
    Some((BlockPos::new(x, y, z), tag.int("ExactTeleport").unwrap_or(0) != 0))
}

fn center(pos: BlockPos) -> [f64; 3] {
    [f64::from(pos.x) + 0.5, f64::from(pos.y), f64::from(pos.z) + 0.5]
}

impl World {
    /// Remembers the portals and gateways of a chunk that just became available.
    pub fn note_rifts(&mut self, pos: ChunkPos) {
        let Some(live) = self.live(pos) else { return };
        let mut found = Vec::new();
        for (key, entity) in &live.chunk.block_entities {
            let at = live.chunk.entity_pos(*key);
            if let Some(mut rift) = Rift::of(self.data.block(live.chunk.get(at.x, at.y, at.z)).short_name()) {
                if let BlockEntity::Other(tag) = entity {
                    rift.age = tag.int("Age").unwrap_or(0);
                }
                found.push((at, rift));
            }
        }
        self.rifts.extend(found);
    }

    /// The portal or gateway something touches on its way from `before` to here
    fn rift_touched(&self, body: Aabb, way: [f64; 3]) -> Option<(BlockPos, bool)> {
        if self.rifts.is_empty() {
            return None;
        }
        let steps = (distance(way, [0.0; 3]) / 0.25).ceil().clamp(1.0, 40.0);
        (0..steps as i32).find_map(|step| {
            let back = way.map(|v| -v * f64::from(step) / steps);
            let body = Aabb {
                min: std::array::from_fn(|i| body.min[i] + back[i]),
                max: std::array::from_fn(|i| body.max[i] + back[i]),
            };
            body.blocks().find_map(|pos| {
                let rift = self.rifts.get(&pos)?;
                // The surface of a portal lies in the middle of its block.
                let (low, high) = if rift.gateway { (0.0, 1.0) } else { (0.375, 0.75) };
                let y = f64::from(pos.y);
                (body.max[1] > y + low && body.min[1] < y + high).then_some((pos, rift.gateway))
            })
        })
    }

    /// Nothing but air in the whole chunk. `None` while it is being loaded.
    fn is_void(&mut self, pos: ChunkPos) -> Option<bool> {
        if !self.request(pos) {
            return None;
        }
        Some(self.live(pos)?.chunk.sections.iter().all(|section| section.non_air == 0))
    }

    /// Highest full block around a place, or the place itself if there is none
    fn highest(&self, around: BlockPos, reach: i32, bedrock: bool) -> BlockPos {
        let full = |pos: BlockPos| {
            let state = self.block(pos);
            self.data.has(state, state_flags::FULL_COLLISION) && (bedrock || state != self.data.known.bedrock)
        };
        let mut best: Option<BlockPos> = None;
        for (dx, dz) in (-reach..=reach).flat_map(|x| (-reach..=reach).map(move |z| (x, z))) {
            if (dx, dz) == (0, 0) && !bedrock {
                continue;
            }
            let (x, z) = (around.x + dx, around.z + dz);
            let least = best.map_or(self.dim.min_y(), |pos| pos.y);
            let top = self.surface(x, z).unwrap_or(least).min(self.dim.max_y() - 1);
            let found = (least + 1..=top).rev().map(|y| BlockPos::new(x, y, z)).find(|pos| full(*pos));
            best = found.or(best);
        }
        best.unwrap_or(around)
    }

    /// Place on the ground of this chunk that is closest to the center of the world
    fn landing(&self, chunk: ChunkPos) -> Option<BlockPos> {
        let stone = self.data.block_id("end_stone")?;
        let open = |pos: BlockPos| !self.data.has(self.block(pos), state_flags::FULL_COLLISION);
        let far = |pos: &BlockPos| [pos.x, pos.y, pos.z].map(|v| (f64::from(v) + 0.5).powi(2)).iter().sum::<f64>();
        let columns = (0..16).flat_map(|z| (0..16).map(move |x| (chunk.x * 16 + x, chunk.z * 16 + z)));
        let cells = columns.flat_map(|(x, z)| {
            let top = self.surface(x, z).unwrap_or(0);
            (30..=top).map(move |y| BlockPos::new(x, y, z))
        });
        cells
            .filter(|pos| self.data.block_of[usize::from(self.block(*pos))] == stone)
            .filter(|pos| open(pos.offset(0, 1, 0)) && open(pos.offset(0, 2, 0)))
            .min_by(|a, b| far(a).total_cmp(&far(b)).then((a.z, a.y, a.x).cmp(&(b.z, b.y, b.x))))
    }

    /// Looks for the place far out to which a gateway leads. `None` while chunks are being loaded.
    fn search_exit(&mut self, from: BlockPos) -> Option<BlockPos> {
        let length = f64::from(from.x).hypot(f64::from(from.z)).max(1e-4);
        let way = [f64::from(from.x) / length, f64::from(from.z) / length];
        let cell = |far: f64| ChunkPos::new((way[0] * far / 16.0).floor() as i32, (way[1] * far / 16.0).floor() as i32);
        // Whatever may come next is loaded ahead, one after the other would take too long.
        for i in -3..=3 {
            self.request(cell(FAR + f64::from(i) * 16.0));
        }
        let mut far = FAR;
        for _ in 0..16 {
            if self.is_void(cell(far))? {
                break;
            }
            far -= 16.0;
        }
        for _ in 0..16 {
            for i in 1..=4 {
                self.request(cell(far + f64::from(i) * 16.0));
            }
            if !self.is_void(cell(far))? {
                break;
            }
            far += 16.0;
        }
        let place = [way[0] * far, way[1] * far];
        if !self.request(cell(far)) {
            return None;
        }
        let pos = self.landing(cell(far));
        let new = BlockPos::new((place[0] + 0.5).floor() as i32, 75, (place[1] + 0.5).floor() as i32);
        if !self.gather(pos.unwrap_or(new), 20) {
            return None;
        }
        let pos = pos.unwrap_or_else(|| {
            let stone = self.data.parse_state("end_stone").unwrap_or(0);
            for by in island(new.pack()) {
                self.place(new.offset(by.x, by.y, by.z), stone);
            }
            new
        });
        Some(self.highest(pos, 16, true).offset(0, 10, 0))
    }

    /// Builds a gateway around this place.
    pub fn build_gateway(&mut self, pos: BlockPos, exit: Option<BlockPos>) {
        let state = self.data.parse_state("end_gateway").unwrap_or(0);
        for (by, part) in gateway() {
            let state = match part {
                Some(true) => self.data.known.bedrock,
                Some(false) => 0,
                None => state,
            };
            self.place(pos.offset(by.x, by.y, by.z), state);
        }
        self.set_exit(pos, exit);
    }

    fn set_exit(&mut self, pos: BlockPos, exit: Option<BlockPos>) {
        let age = self.rifts.get(&pos).map_or(0, |rift| rift.age);
        let mut tag = Compound::new().with("id", "minecraft:end_gateway").with("Age", Nbt::Long(age));
        if let Some(exit) = exit {
            tag.put("exit_portal", Nbt::IntArray(vec![exit.x, exit.y, exit.z]));
        }
        self.set_entity(pos, BlockEntity::Other(tag));
    }

    /// Where someone comes out who enters this gateway. `None` while it is still being looked for,
    /// `Some(None)` if it leads nowhere.
    fn beyond_gateway(&mut self, pos: BlockPos) -> Option<Option<[f64; 3]>> {
        let (exit, exact) = match exit_of(self.entity(pos)) {
            Some(known) => known,
            None if self.dim != Dim::End => return Some(None),
            None => {
                let exit = self.search_exit(pos)?;
                self.build_gateway(exit, Some(pos));
                self.set_exit(pos, Some(exit));
                (exit, false)
            }
        };
        if !self.gather(exit, 8) {
            return None;
        }
        let out = if exact { exit } else { self.highest(exit.offset(0, 2, 0), 5, false).offset(0, 1, 0) };
        Some(Some(center(out)))
    }

    /// Clears the platform on which travelers arrive in the End.
    fn build_platform(&mut self, rng: &mut Rng) {
        let around = |r: i32| (-r..=r).flat_map(move |x| (-r..=r).map(move |z| (x, z)));
        for (y, (x, z)) in (-1..3).flat_map(|y| around(2).map(move |xz| (y, xz))) {
            let pos = ARRIVAL.offset(x, y, z);
            let state = if y < 0 { self.data.known.obsidian } else { 0 };
            if self.block(pos) == state {
                continue;
            }
            self.demolish(pos, rng);
            self.place(pos, state);
        }
    }

    /// Is there a complete ring of eyes around a frame that was just filled? The result is the middle.
    fn ring_around(&self, frame: BlockPos) -> Option<BlockPos> {
        let eyed = |pos: BlockPos, facing: &str| {
            let state = self.block(pos);
            self.data.block(state).short_name() == "end_portal_frame"
                && self.data.prop(state, "eye") == Some("true")
                && self.data.prop(state, "facing") == Some(facing)
        };
        let complete = |middle: &BlockPos| {
            (-1..=1).all(|i| {
                eyed(middle.offset(i, 0, -2), "south")
                    && eyed(middle.offset(i, 0, 2), "north")
                    && eyed(middle.offset(-2, 0, i), "east")
                    && eyed(middle.offset(2, 0, i), "west")
            })
        };
        let middles = (-2..=2).flat_map(|x| (-2..=2).map(move |z| frame.offset(x, 0, z)));
        middles.into_iter().find(complete)
    }
}

/// Where a passage leads: dimension, place and, if it is prescribed, the view
type Beyond = (Dim, [f64; 3], Option<f32>);

impl Server {
    // ---- Portals and gateways --------------------------------------------------------

    /// Lets the gateways age and prepares the End for whoever approaches a portal.
    pub fn tick_rifts(&mut self) {
        if self.world.rifts.is_empty() {
            return;
        }
        let mut flashes = Vec::new();
        let mut due = Vec::new();
        for (pos, rift) in self.world.rifts.iter_mut().filter(|(_, rift)| rift.gateway) {
            rift.age += 1;
            if rift.rest > 0 {
                rift.rest -= 1;
            } else if rift.age % FLASH == 0 {
                rift.rest = PAUSE;
                flashes.push(*pos);
            }
            if rift.age == DAWN || rift.age % FLASH == 0 {
                due.push((*pos, rift.age));
            }
        }
        flashes.into_iter().for_each(|pos| self.flash(pos));
        for (pos, age) in due {
            if let Some(BlockEntity::Other(tag)) = self.world.entity_mut(pos) {
                tag.put("Age", Nbt::Long(age));
            }
        }
        if self.world.dim != Dim::End && self.world.tick.is_multiple_of(10) && self.has_dim(Dim::End) {
            let near = |pos: &BlockPos| self.players.locals().any(|(_, p)| distance(p.pos, center(*pos)) < NEAR);
            if self.world.rifts.iter().any(|(pos, rift)| !rift.gateway && near(pos)) {
                self.visit(Dim::End, |server| server.world.gather(ARRIVAL, 8));
            }
        }
    }

    fn flash(&mut self, pos: BlockPos) {
        let block = self.data.block_of[usize::from(self.world.block(pos))];
        self.tracker.emit(ChunkPos::of(pos), &packets::block_event(pos, 1, 0, block));
    }

    /// Where the portal or gateway at this place leads. `None` while the way is being prepared,
    /// `Some(None)` if there is none.
    fn beyond(&mut self, pos: BlockPos, gateway: bool) -> Option<Option<Beyond>> {
        let here = self.world.dim;
        if !gateway {
            if here == Dim::End {
                let yaw = self.level.spawn_yaw;
                let spawn = self.level.spawn;
                return self.visit(Dim::Overworld, |server| {
                    let ready = server.world.gather(spawn, 1);
                    ready.then(|| Some((Dim::Overworld, server.spawn_position(None), Some(yaw))))
                });
            }
            if !self.has_dim(Dim::End) {
                return Some(None);
            }
            return self.visit(Dim::End, |server| {
                if !server.world.gather(ARRIVAL, 4) {
                    return None;
                }
                server.world.build_platform(&mut server.rng);
                server.world.calm(&server.tables, &mut server.rng);
                Some(Some((Dim::End, center(ARRIVAL), Some(90.0))))
            });
        }
        let out = self.world.beyond_gateway(pos)?;
        self.world.calm(&self.tables, &mut self.rng);
        Some(out.map(|at| (here, at, None)))
    }

    /// Uses up a gateway for a moment. `false` if it is still resting.
    fn enter_gateway(&mut self, pos: BlockPos) -> bool {
        let Some(rift) = self.world.rifts.get_mut(&pos) else { return false };
        if rift.rest > 0 {
            return false;
        }
        rift.rest = PAUSE;
        self.flash(pos);
        true
    }

    /// Notes which portal or gateway a body gets into, or keeps to the one it is waiting in.
    fn rift_for(&mut self, waiting: Option<BlockPos>, body: Aabb, way: [f64; 3]) -> Option<(BlockPos, bool)> {
        if let Some(pos) = waiting {
            return self.world.rifts.get(&pos).map(|rift| (pos, rift.gateway));
        }
        let (pos, gateway) = self.world.rift_touched(body, way)?;
        (!gateway || self.enter_gateway(pos)).then_some((pos, gateway))
    }

    /// A player gets into an end portal or a gateway. Called every tick.
    pub fn tick_voyage(&mut self, pid: Pid) {
        if self.world.rifts.is_empty() {
            return;
        }
        let player = &self.players[pid];
        if player.vehicle.is_some() || !player.alive() {
            return;
        }
        let way: [f64; 3] = std::array::from_fn(|i| player.pos[i] - player.trail[1][i]);
        let way = if distance(way, [0.0; 3]) > 10.0 { [0.0; 3] } else { way };
        let (body, passage) = (player.body(), &player.passage);
        if passage.rest > 0 {
            if self.world.rift_touched(body, way).is_some() {
                self.players[pid].passage.rest = crate::portals::REST[0];
            }
            return;
        }
        let waiting = passage.beyond;
        let Some((pos, gateway)) = self.rift_for(waiting, body, way) else {
            self.players[pid].passage.beyond = None;
            return;
        };
        self.players[pid].passage.beyond = Some(pos);
        let home = !gateway && self.world.dim == Dim::End;
        if home && !self.players[pid].seen_credits {
            self.players[pid].passage = Default::default();
            self.roll_credits(pid);
            return;
        }
        let found = if home {
            self.homecoming(pid, true).map(|(dim, pos, _)| Some((dim, pos, Some(self.level.spawn_yaw))))
        } else {
            self.beyond(pos, gateway)
        };
        let Some(found) = found else { return };
        self.players[pid].passage.beyond = None;
        self.players[pid].passage.rest = crate::portals::REST[0];
        if let Some((dim, at, yaw)) = found {
            let (own, pitch) = (self.players[pid].yaw, self.players[pid].pitch);
            self.journey(pid, dim, at, yaw.unwrap_or(own), pitch);
            if !gateway {
                self.chime(pid);
            }
        }
    }

    /// The game is won: the player leaves the world until they have seen the credits.
    fn roll_credits(&mut self, pid: Pid) {
        self.depart(pid);
        let tick = self.world.tick;
        let player = &mut self.players[pid];
        (player.seen_credits, player.credits, player.dead) = (true, true, Some(tick));
        player.out.send(packets::game_event(game::WIN, 0.0));
    }

    /// Everything else in an end portal or a gateway. The result is where it comes out.
    pub fn carry_beyond(&mut self, index: usize) -> Option<Beyond> {
        let entity = self.entities.get(index)?;
        let way = if matches!(entity.kind, Kind::Missile(_)) { entity.velocity } else { [0.0; 3] };
        let (body, rest, waiting) = (entity.body(), entity.passage.rest, entity.passage.beyond);
        if rest > 0 {
            if self.world.rift_touched(body, way).is_some() {
                self.entities.get_mut(index)?.passage.rest = crate::portals::REST[1];
            }
            return None;
        }
        // Whoever has not beaten the game yet cannot sneak out on a horse.
        let entity = self.entities.get(index)?;
        let novice = |id: &i32| self.players.by_entity(*id).is_some_and(|pid| !self.players[pid].seen_credits);
        let barred = self.world.dim == Dim::End && entity.riders.iter().any(novice);
        let found = self.rift_for(waiting, body, way).filter(|(_, gateway)| *gateway || !barred);
        let Some((pos, gateway)) = found else {
            self.entities.get_mut(index)?.passage.beyond = None;
            return None;
        };
        let beyond = self.beyond(pos, gateway);
        let entity = self.entities.get_mut(index)?;
        entity.passage.beyond = beyond.is_none().then_some(pos);
        if beyond.is_none() {
            // It stays inside until the other side is there.
            (entity.pos, entity.velocity) = (center(pos), [0.0; 3]);
            entity.set_resting(false);
        }
        let (dim, mut at, yaw) = beyond??;
        if !gateway && dim == Dim::End {
            at[1] += 1.0;
        }
        Some((dim, at, yaw))
    }

    // ---- Ender pearls ----------------------------------------------------------------

    /// Takes whoever threw an ender pearl to where it landed.
    pub fn follow_pearl(&mut self, owner: i32, at: [f64; 3], rest: i32) {
        let there = self.world.dim;
        let Some(pid) = self.players.anywhere(owner).filter(|pid| self.is_alive(*pid)) else { return };
        let player = &self.players[pid];
        let (from, pos, yaw, pitch) = (player.dim, player.pos, player.yaw, player.pitch);
        if from != there && (player.vehicle.is_some() || from == Dim::End && !player.seen_credits) {
            return;
        }
        if player.sleeping.is_some() {
            return;
        }
        let rules = &self.level.rules;
        let vermin = rules.spawn_mobs && rules.spawn_monsters && self.level.difficulty > 0;
        if self.rng.f32() < 0.05
            && vermin
            && let Some(endermite) = species::by_name("endermite")
        {
            self.visit(from, |server| server.spawn_mob(endermite, pos, |mob| mob.head = yaw));
        }
        self.players[pid].passage.rest = self.players[pid].passage.rest.max(rest);
        self.journey(pid, there, at, yaw, pitch);
        self.sound("entity.player.teleport", sound::PLAYERS, at, 1.0, 1.0);
        if self.level.rules.fall_damage {
            self.hurt(pid, "ender_pearl", 5.0, None);
        }
    }

    // ---- Eyes of ender ---------------------------------------------------------------

    /// Puts an eye into the frame of a portal. `false` if there is no place for one.
    pub fn insert_eye(&mut self, pid: Pid, offhand: bool, pos: BlockPos) -> bool {
        let state = self.world.block(pos);
        if self.data.block(state).short_name() != "end_portal_frame" || self.data.prop(state, "eye") == Some("true") {
            return false;
        }
        if !self.may_edit(pid, pos) {
            return true;
        }
        self.world.place(pos, self.data.with(state, "eye", "true"));
        self.consume(pid, offhand);
        self.tracker.emit(ChunkPos::of(pos), &packets::level_event(1503, pos, 0));
        if let Some(middle) = self.world.ring_around(pos) {
            let portal = self.data.parse_state("end_portal").unwrap_or(0);
            for (x, z) in (-1..=1).flat_map(|x| (-1..=1).map(move |z| (x, z))) {
                self.world.place(middle.offset(x, 0, z), portal);
            }
            self.proclaim(1038, middle.offset(1, 0, 1));
        }
        true
    }

    /// An event that everyone notices, in whatever dimension they are.
    pub fn proclaim(&mut self, kind: i32, pos: BlockPos) {
        self.broadcast(&packets::world_event(kind, pos, 0));
    }

    /// Throws an eye that flies towards the next stronghold.
    pub fn throw_eye(&mut self, pid: Pid, offhand: bool) {
        let player = &self.players[pid];
        let seen = self.world.raycast(player.eyes(), player.direction(), 5.0, Aim::Solid);
        if seen.is_some_and(|hit| self.data.block(self.world.block(hit.pos)).short_name() == "end_portal_frame") {
            return;
        }
        let (entity, from, item) = (player.entity, player.block(), player.hand(offhand).with_count(1));
        self.seek((vec!["stronghold".into()], from, 0), None, move |server, found| {
            let Some(found) = found else { return };
            let Some(pid) = server.players.by_entity(entity).filter(|pid| server.is_alive(*pid)) else { return };
            if server.players[pid].hand(offhand).id != item.id {
                return;
            }
            server.release_eye(pid, item, found.pos);
            server.consume(pid, offhand);
        });
    }

    fn release_eye(&mut self, pid: Pid, item: ItemStack, goal: BlockPos) {
        let Some(kind) = self.data.registry_id("minecraft:entity_type", "minecraft:eye_of_ender") else { return };
        let player = &self.players[pid];
        let from = [player.pos[0], player.pos[1] + player.pose.height() / 2.0, player.pos[2]];
        let goal = [f64::from(goal.x), f64::from(goal.y), f64::from(goal.z)];
        let [dx, dz] = [goal[0] - from[0], goal[2] - from[2]];
        let far = dx.hypot(dz);
        let goal = match far > 12.0 {
            true => [from[0] + dx / far * 12.0, from[1] + 8.0, from[2] + dz / far * 12.0],
            false => goal,
        };
        let bolt = Some(Bolt::Eye { goal, lasting: self.rng.below(5) > 0 });
        self.spawn(Kind::Missile(Box::new(Missile { owner: -1, kind, item, arrow: None, bolt })), from, [0.0; 3]);
        let pitch = 0.4 / (self.rng.f32() * 0.4 + 0.8);
        self.sound("entity.ender_eye.launch", sound::NEUTRAL, from, 1.0, pitch);
    }

    /// Moves an eye of ender. `false` if it falls down or bursts.
    pub fn tick_eye(&mut self, index: usize, entity: &mut Entity, goal: [f64; 3], lasting: bool) -> bool {
        entity.pos = std::array::from_fn(|i| entity.pos[i] + entity.velocity[i]);
        entity.velocity = steer(entity.velocity, entity.pos, goal);
        if !self.world.is_loaded(ChunkPos::at(entity.pos[0], entity.pos[2])) {
            return false;
        }
        if entity.age > FLIGHT {
            self.sound("entity.ender_eye.death", sound::NEUTRAL, entity.pos, 1.0, 1.0);
            let Kind::Missile(missile) = &entity.kind else { return false };
            if lasting {
                let stack = missile.item.clone();
                self.spawn(Kind::Item { stack, delay: 0 }, entity.pos, [0.0; 3]);
            } else {
                let packet = packets::level_event(2003, block_at(entity.pos), 0);
                self.tracker.emit(entity.cell, &packet);
            }
            return false;
        }
        self.rehome(index, entity);
        if entity.age.is_multiple_of(4) {
            let sync = self.sync_packet(entity.id, entity.pos, entity.yaw, entity.pitch, false);
            self.tracker.emit(entity.cell, &sync);
        }
        self.tracker.emit(entity.cell, &packets::motion(entity.id, entity.velocity));
        true
    }
}

/// New velocity of an eye of ender on its way
fn steer(old: [f64; 3], pos: [f64; 3], goal: [f64; 3]) -> [f64; 3] {
    let [dx, dz] = [goal[0] - pos[0], goal[2] - pos[2]];
    let length = dx.hypot(dz);
    let mut speed = old[0].hypot(old[2]);
    speed += 0.0025 * (length - speed);
    let mut rise = old[1];
    if length < 1.0 {
        (speed, rise) = (speed * 0.8, rise * 0.8);
    }
    let wanted = if pos[1] - old[1] < goal[1] { 1.0 } else { -1.0 };
    let share = if length > 1e-9 { speed / length } else { 0.0 };
    [dx * share, rise + (wanted - rise) * 0.015, dz * share]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eyes_rise_and_head_for_their_goal() {
        let (mut pos, mut velocity) = ([0.0; 3], [0.0; 3]);
        let goal = [12.0, 8.0, 0.0];
        for _ in 0..FLIGHT {
            pos = std::array::from_fn(|i| pos[i] + velocity[i]);
            velocity = steer(velocity, pos, goal);
        }
        assert!(pos[0] > 6.0 && pos[0] < 14.0 && pos[1] > 4.0 && pos[2].abs() < 1e-9, "{pos:?}");
    }

    #[test]
    fn twelve_eyes_complete_a_portal() {
        let Some(data) = crate::circuits::game_data() else { return };
        let mut world = World::lab(data, "eyes");
        let frame = data.parse_state("end_portal_frame").unwrap();
        let middle = BlockPos::new(5, 10, 5);
        let put = |world: &mut World, x: i32, z: i32, facing: &str| {
            let state = data.with(data.with(frame, "facing", facing), "eye", "true");
            world.set(middle.offset(x, 0, z), state);
        };
        for i in -1..=1 {
            put(&mut world, i, -2, "south");
            put(&mut world, i, 2, "north");
            put(&mut world, -2, i, "east");
            assert_eq!(world.ring_around(middle.offset(0, 0, 2)), None);
            put(&mut world, 2, i, "west");
        }
        assert_eq!(world.ring_around(middle.offset(0, 0, 2)), Some(middle));
        assert_eq!(world.ring_around(middle.offset(-2, 0, 1)), Some(middle));
        put(&mut world, 2, 0, "east");
        assert_eq!(world.ring_around(middle.offset(0, 0, 2)), None);
    }

    #[test]
    fn gateways_lead_next_to_the_highest_block() {
        let Some(data) = crate::circuits::game_data() else { return };
        let mut world = World::lab(data, "gateway");
        world.dim = Dim::End;
        let stone = data.parse_state("end_stone").unwrap();
        for x in 0..8 {
            world.set(BlockPos::new(x, 60, 4), stone);
        }
        world.set(BlockPos::new(3, 62, 4), stone);
        let pos = BlockPos::new(3, 70, 4);
        world.build_gateway(pos, Some(pos));
        assert_eq!(world.rifts.len(), 1);
        assert_eq!(world.highest(pos.offset(0, 2, 0), 5, false).y, 60);
        assert_eq!(world.highest(pos, 5, true), BlockPos::new(3, 72, 4));
        assert_eq!(exit_of(world.entity(pos)), Some((pos, false)));
        let inside = Aabb::standing([3.5, 70.0, 4.5], 0.6, 1.8);
        assert_eq!(world.rift_touched(inside, [0.0; 3]), Some((pos, true)));
        // Fast things are noticed on the way.
        let past = Aabb::standing([3.5, 70.3, 8.5], 0.25, 0.25);
        assert_eq!(world.rift_touched(past, [0.0, 0.0, 6.0]), Some((pos, true)));
        assert_eq!(world.rift_touched(past, [0.0; 3]), None);
        world.set(pos, 0);
        assert!(world.rifts.is_empty());
    }
}
