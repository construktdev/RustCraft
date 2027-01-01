//! Nether portals: lighting the frame, passing through and finding or building the way out.

use rc_data::state_flags;
use rc_protocol::BlockPos;
use rc_world::{ChunkPos, Dim};
use rustc_hash::FxHashSet;

use crate::entity::{Entity, Kind};
use crate::motion::Aabb;
use crate::packets;
use crate::player::{GameMode, Relay, WIDTH};
use crate::server::Server;
use crate::species;
use crate::world::{Pid, World};

/// Largest width and height of the opening
const LARGEST: i32 = 21;
/// How far around the target an existing portal is used: in the Nether and in the Overworld
const REACH: [i32; 2] = [16, 128];
/// How far around the target there is a search for a building site
const SITE: i32 = 16;
/// Ticks until the next passage: for players and for everything else
pub const REST: [i32; 2] = [10, 300];

/// Horizontal axis of a portal: `x` or `z`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    X,
    Z,
}

impl Axis {
    const fn other(self) -> Self {
        match self {
            Self::X => Self::Z,
            Self::Z => Self::X,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::X => "x",
            Self::Z => "z",
        }
    }

    /// Index of the coordinate along the axis
    const fn index(self) -> usize {
        match self {
            Self::X => 0,
            Self::Z => 2,
        }
    }

    const fn along(self, pos: BlockPos, steps: i32) -> BlockPos {
        match self {
            Self::X => pos.offset(steps, 0, 0),
            Self::Z => pos.offset(0, 0, steps),
        }
    }
}

/// Opening of a portal. `corner` is the lowest cell with the smallest coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opening {
    pub axis: Axis,
    pub corner: BlockPos,
    pub width: i32,
    pub height: i32,
}

impl Opening {
    fn cells(self) -> impl Iterator<Item = BlockPos> {
        (0..self.height)
            .flat_map(move |y| (0..self.width).map(move |i| self.axis.along(self.corner.offset(0, y, 0), i)))
    }

    /// Place in this opening that corresponds to `pos` in the opening `from`, and by how much the
    /// view turns.
    fn matching(self, from: Self, pos: [f64; 3], (width, height): (f64, f64)) -> ([f64; 3], f32) {
        let share = |at: f64, start: i32, free: f64| match free > 0.0 {
            true => ((at - f64::from(start)) / free).clamp(0.0, 1.0),
            false => 0.0,
        };
        let coordinate = |p: BlockPos, i: usize| [p.x, p.y, p.z][i];
        let (along, across) = (from.axis.index(), from.axis.other().index());
        let free = f64::from(from.width) - width;
        let side = if free > 0.0 { share(pos[along] - width / 2.0, coordinate(from.corner, along), free) } else { 0.5 };
        let up = share(pos[1], from.corner.y, f64::from(from.height) - height);
        let deep = pos[across] - f64::from(coordinate(from.corner, across)) - 0.5;

        let mut out = [f64::from(self.corner.x), f64::from(self.corner.y), f64::from(self.corner.z)];
        out[self.axis.index()] += width / 2.0 + (f64::from(self.width) - width) * side;
        out[1] += ((f64::from(self.height) - height) * up).max(0.0);
        out[self.axis.other().index()] += 0.5 + deep;
        (out, if self.axis == from.axis { 0.0 } else { 90.0 })
    }
}

/// Progress of a body on its way through a portal
#[derive(Clone, Debug, Default)]
pub struct Passage {
    time: i32,
    /// Ticks in which portals have no effect
    pub rest: i32,
    /// Where the way out is being looked for
    goal: Option<BlockPos>,
    /// End portal or gateway in which it waits for the other side
    pub beyond: Option<BlockPos>,
}

impl World {
    fn portal_axis(&self, pos: BlockPos) -> Option<Axis> {
        let state = self.get(pos)?;
        (self.data.block_of[usize::from(state)] == self.portal).then(|| match self.data.prop(state, "axis") {
            Some("z") => Axis::Z,
            _ => Axis::X,
        })
    }

    fn frames(&self, pos: BlockPos) -> bool {
        self.data.block_of[usize::from(self.block(pos))] == self.data.block_of[usize::from(self.data.known.obsidian)]
    }

    /// Opening around a cell within a complete frame, and how many cells are already filled.
    fn opening(&self, mut pos: BlockPos, axis: Axis) -> Option<(Opening, i32)> {
        let free = |p: BlockPos| {
            self.get(p).is_some_and(|state| {
                let block = self.data.block_of[usize::from(state)];
                self.data.is_air(state) || block == self.portal || self.data.block(state).short_name().ends_with("fire")
            })
        };
        let lowest = self.dim.min_y().max(pos.y - LARGEST);
        while pos.y > lowest && free(pos.offset(0, -1, 0)) {
            pos.y -= 1;
        }
        // Distance to the side of the frame, above a closed floor
        let edge = |pos: BlockPos, sign: i32| {
            for i in 0..=LARGEST {
                let p = axis.along(pos, i * sign);
                if !free(p) {
                    return self.frames(p).then_some(i);
                }
                if !self.frames(p.offset(0, -1, 0)) {
                    return None;
                }
            }
            None
        };
        let corner = axis.along(pos, 1 - edge(pos, -1).filter(|i| *i > 0)?);
        let width = edge(corner, 1).filter(|width| (2..=LARGEST).contains(width))?;
        let row = |y: i32| corner.offset(0, y, 0);
        let height = (0..LARGEST)
            .find(|y| {
                let sides = [-1, width].iter().all(|i| self.frames(axis.along(row(*y), *i)));
                !sides || (0..width).any(|i| !free(axis.along(row(*y), i)))
            })
            .unwrap_or(LARGEST);
        if height < 3 || (0..width).any(|i| !self.frames(axis.along(row(height), i))) {
            return None;
        }
        let opening = Opening { axis, corner, width, height };
        let filled = opening.cells().filter(|p| self.portal_axis(*p).is_some()).count() as i32;
        Some((opening, filled))
    }

    /// Can a flame here open a portal?
    pub fn gate_around(&self, pos: BlockPos) -> Option<Opening> {
        [Axis::X, Axis::Z]
            .into_iter()
            .find_map(|axis| self.opening(pos, axis).filter(|(_, filled)| *filled == 0))
            .map(|(gate, _)| gate)
    }

    /// Fills a frame.
    pub fn open_gate(&mut self, gate: Opening) {
        let block = self.data.blocks[usize::from(self.portal)].default_state;
        let state = self.data.with(block, "axis", gate.axis.name());
        gate.cells().for_each(|pos| _ = self.set(pos, state));
    }

    /// Does the frame around this portal block still hold?
    pub fn gate_holds(&self, pos: BlockPos) -> bool {
        let Some(axis) = self.portal_axis(pos) else { return false };
        // What is not loaded cannot be judged.
        let end = |sign: i32| (1..=LARGEST).map(|i| axis.along(pos, i * sign)).find(|p| self.portal_axis(*p).is_none());
        [-1, 1].into_iter().filter_map(end).any(|p| self.get(p).is_none())
            || self.opening(pos, axis).is_some_and(|(gate, filled)| filled == gate.width * gate.height)
    }

    /// The portal blocks of the same kind around this one
    fn gate_at(&self, pos: BlockPos) -> Option<Opening> {
        let axis = self.portal_axis(pos)?;
        let reach = |go: &dyn Fn(i32) -> BlockPos| {
            (1..LARGEST).take_while(|i| self.portal_axis(go(*i)) == Some(axis)).count() as i32
        };
        let (left, right) = (reach(&|i| axis.along(pos, -i)), reach(&|i| axis.along(pos, i)));
        let (down, up) = (reach(&|i| pos.offset(0, -i, 0)), reach(&|i| pos.offset(0, i, 0)));
        let corner = axis.along(pos, -left).offset(0, -down, 0);
        Some(Opening { axis, corner, width: left + right + 1, height: down + up + 1 })
    }

    /// Remembers the portals of a chunk that just became available.
    pub fn note_portals(&mut self, pos: ChunkPos) {
        let Some(live) = self.live(pos) else { return };
        let block = self.portal;
        let is = |state: u16| self.data.block_of[usize::from(state)] == block;
        let mut found = Vec::new();
        for (section, i) in live.chunk.sections.iter().zip(0u32..) {
            if section.blocks.may_contain(is) {
                found.extend(
                    (0..4096)
                        .filter(|cell| is(section.blocks.get(*cell as usize)))
                        .map(|cell| live.chunk.entity_pos(i << 12 | cell)),
                );
            }
        }
        self.portals.extend(found);
    }

    /// Are all chunks around this place loaded? Requests those that are missing.
    pub fn gather(&mut self, pos: BlockPos, reach: i32) -> bool {
        let mut ready = true;
        for z in (pos.z - reach) >> 4..=(pos.z + reach) >> 4 {
            for x in (pos.x - reach) >> 4..=(pos.x + reach) >> 4 {
                ready &= self.request(ChunkPos::new(x, z));
            }
        }
        ready
    }

    /// The portal at which someone comes out who is heading for `goal`. `None` while the chunks there
    /// are still being loaded, `Some(None)` if there is none and none is to be built.
    fn way_out(&mut self, goal: BlockPos, axis: Axis, build: bool) -> Option<Option<Opening>> {
        let reach = REACH[usize::from(self.dim == Dim::Overworld)];
        loop {
            let near = |p: &&BlockPos| (p.x - goal.x).abs() <= reach && (p.z - goal.z).abs() <= reach;
            let distance = |p: &&BlockPos| {
                let [x, y, z] = [p.x - goal.x, p.y - goal.y, p.z - goal.z].map(i64::from);
                (x * x + y * y + z * z, p.y, p.x, p.z)
            };
            let Some(pos) = self.portals.iter().filter(near).min_by_key(distance).copied() else { break };
            if !self.gather(pos, 1) {
                return None;
            }
            match self.gate_at(pos) {
                // Large ones continue in the next chunk.
                Some(gate) if !self.gather(gate.corner, gate.width) => return None,
                Some(_) => return Some(self.gate_at(pos)),
                None => _ = self.portals.remove(&pos),
            }
        }
        if !build {
            return Some(None);
        }
        self.gather(goal, SITE + 4).then(|| Some(self.build_gate(goal, axis)))
    }

    /// Would the opening have room here, with solid ground below?
    fn has_room(&self, pos: BlockPos, axis: Axis, aside: i32) -> bool {
        (-1..3).all(|i| {
            (-1..4).all(|y| {
                let p = axis.other().along(axis.along(pos, i), aside).offset(0, y, 0);
                if y < 0 { self.data.has(self.block(p), state_flags::SOLID) } else { self.gives_way(p) }
            })
        })
    }

    /// Could something else stand here? Fluids stay.
    fn gives_way(&self, pos: BlockPos) -> bool {
        let state = self.block(pos);
        self.data.has(state, state_flags::AIR | state_flags::REPLACEABLE)
            && self.data.fluid[usize::from(state)] == 0
            && !self.waterlogged(state)
    }

    /// Builds a portal as close as possible to this place, in an emergency floating in the air.
    fn build_gate(&mut self, goal: BlockPos, axis: Axis) -> Opening {
        let (lowest, highest) = (self.dim.min_y(), self.dim.roof() - 1);
        // Closest place with space on both sides, and closest one of all
        let mut best: [Option<(i64, BlockPos)>; 2] = [None; 2];
        for column in spiral(goal, SITE) {
            let mut y = self.surface(column.x, column.z).unwrap_or(lowest).min(highest);
            while y >= lowest {
                let at = |y: i32| BlockPos::new(column.x, y, column.z);
                if self.gives_way(at(y)) {
                    let first = y;
                    while y > lowest && self.gives_way(at(y - 1)) {
                        y -= 1;
                    }
                    let gap = first - y;
                    if y + 4 <= highest && (gap == 0 || gap >= 3) && self.has_room(at(y), axis, 0) {
                        let [dx, dy, dz] = [column.x - goal.x, y - goal.y, column.z - goal.z].map(i64::from);
                        let distance = dx * dx + dy * dy + dz * dz;
                        let wide = self.has_room(at(y), axis, -1) && self.has_room(at(y), axis, 1);
                        let slot = &mut best[usize::from(!wide)];
                        if slot.is_none_or(|(least, _)| distance < least) {
                            *slot = Some((distance, at(y)));
                        }
                    }
                }
                y -= 1;
            }
        }
        let known = self.data.known;
        let corner = if let Some((_, corner)) = best[0].or(best[1]) {
            corner
        } else {
            let start = (lowest + 1).max(70);
            let corner = axis.along(goal, -1);
            let corner = BlockPos::new(corner.x, goal.y.clamp(start, highest - 9), corner.z);
            for (aside, i) in (-1..2).flat_map(|aside| (0..2).map(move |i| (aside, i))) {
                for y in -1..3 {
                    let pos = axis.other().along(axis.along(corner, i), aside).offset(0, y, 0);
                    self.place(pos, if y < 0 { known.obsidian } else { known.air });
                }
            }
            corner
        };
        for (i, y) in (-1..3).flat_map(|i| (-1..4).map(move |y| (i, y))) {
            if matches!(i, -1 | 2) || matches!(y, -1 | 3) {
                self.place(axis.along(corner, i).offset(0, y, 0), known.obsidian);
            }
        }
        let gate = Opening { axis, corner, width: 2, height: 3 };
        self.open_gate(gate);
        gate
    }
}

/// Columns around a place in growing circles, eastwards and southwards first as in the game.
fn spiral(center: BlockPos, radius: i32) -> impl Iterator<Item = BlockPos> {
    let mut pos = center.offset(0, 0, 1);
    let steps = [(0, -1), (1, 0), (0, 1), (-1, 0)];
    let legs = (1..=4 * radius).map(|leg| (leg as usize % 4, (leg - 1) / 2 + 1));
    let last = (1, 2 * radius);
    std::iter::once((0, 1)).chain(legs).chain([last]).flat_map(|(side, length)| (0..length).map(move |_| side)).map(
        move |side| {
            let (x, z) = steps[side];
            pos = pos.offset(x, 0, z);
            pos
        },
    )
}

impl Server {
    /// Lets a body advance in the portal it stands in. The result is where it comes out.
    #[expect(clippy::too_many_arguments, reason = "players and entities have nothing else in common")]
    fn pass(
        &mut self,
        passage: &mut Passage,
        body: Aabb,
        pos: [f64; 3],
        size: (f64, f64),
        wait: i32,
        rest: i32,
        build: bool,
    ) -> Option<(Dim, [f64; 3], f32)> {
        passage.rest = (passage.rest - 1).max(0);
        let inside = match self.world.portals.is_empty() {
            true => None,
            false => body.blocks().find(|p| self.world.portals.contains(p) && self.world.portal_axis(*p).is_some()),
        };
        let Some(inside) = inside else {
            (passage.time, passage.goal) = ((passage.time - 4).max(0), None);
            return None;
        };
        if passage.rest > 0 {
            passage.rest = rest;
            return None;
        }
        passage.time += 1;
        let here = self.world.dim;
        let there = match here {
            Dim::Overworld => Dim::Nether,
            Dim::Nether => Dim::Overworld,
            // Nether portals lead nowhere in the End.
            Dim::End => return None,
        };
        if passage.time <= wait || !self.has_dim(there) {
            return None;
        }
        let from = self.world.gate_at(inside)?;
        let goal = *passage.goal.get_or_insert_with(|| {
            let [x, z] = [0, 2].map(|i| (pos[i] * here.scale() / there.scale()).clamp(-2.999_987_2e7, 2.999_987_2e7));
            BlockPos::new(x.floor() as i32, pos[1].floor() as i32, z.floor() as i32)
        });
        let gate = self.visit(there, |server| {
            let gate = server.world.way_out(goal, from.axis, build);
            server.world.calm(&server.tables, &mut server.rng);
            gate
        })?;
        *passage = Passage { rest, ..Passage::default() };
        let (at, turn) = gate?.matching(from, pos, size);
        Some((there, at, turn))
    }

    /// A player stands in a portal, or no longer does.
    pub fn tick_passage(&mut self, pid: Pid) {
        let player = &mut self.players[pid];
        if player.vehicle.is_some() || !player.alive() {
            return;
        }
        let rules = &self.level.rules;
        let wait = match player.mode {
            GameMode::Creative | GameMode::Spectator => rules.players_nether_portal_creative_delay,
            _ => rules.players_nether_portal_default_delay,
        };
        let (build, size) = (player.mode != GameMode::Spectator, (WIDTH, player.pose.height()));
        let (body, pos, yaw, pitch) = (player.body(), player.pos, player.yaw, player.pitch);
        let mut passage = std::mem::take(&mut player.passage);
        let found = self.pass(&mut passage, body, pos, size, wait, REST[0], build);
        self.players[pid].passage = passage;
        if let Some((dim, pos, turn)) = found {
            self.journey(pid, dim, pos, yaw + turn, pitch);
            self.chime(pid);
        } else {
            self.tick_voyage(pid);
        }
    }

    /// The sound of the passage, only for whoever made it
    pub fn chime(&mut self, pid: Pid) {
        self.players[pid].out.send(packets::level_event(1032, BlockPos::new(0, 0, 0), 0));
    }

    /// Everything else in a portal goes through at once, together with whoever sits on it.
    pub fn send_through(&mut self, index: usize) {
        if self.world.portals.is_empty()
            && self.world.rifts.is_empty()
            && self.entities.get(index).is_none_or(|e| e.passage.rest == 0)
        {
            return;
        }
        let Some(entity) = self.entities.get_mut(index) else { return };
        let stays = match &entity.kind {
            Kind::Mob(mob) => matches!(mob.species.name, "ender_dragon" | "wither") || !mob.alive(),
            Kind::Prop(prop) => prop.fixed(),
            Kind::Missile(missile) => missile.bolt.is_some(),
            _ => false,
        };
        if stays || entity.vehicle.is_some() {
            return;
        }
        let (body, pos, size) = (entity.body(), entity.pos, entity.size());
        let (yaw, velocity, riders) = (entity.yaw, entity.velocity, entity.riders.clone());
        let mut passage = std::mem::take(&mut entity.passage);
        let players: FxHashSet<Pid> = riders.iter().filter_map(|id| self.players.by_entity(*id)).collect();
        let rest = REST[usize::from(players.is_empty())];
        let found = self.pass(&mut passage, body, pos, size, 0, rest, true);
        let waits = passage.goal.is_some();
        if let Some(entity) = self.entities.get_mut(index) {
            entity.passage = passage.clone();
            if waits {
                // Otherwise it would fall asleep in front of the gate.
                entity.set_resting(false);
            }
        }
        let found = found.map(|(dim, at, turn)| (dim, at, yaw + turn, turn != 0.0));
        let found = found.or_else(|| {
            let (dim, at, look) = self.carry_beyond(index)?;
            passage = Passage { rest, ..Passage::default() };
            Some((dim, at, look.unwrap_or(yaw), false))
        });
        let Some((dim, at, yaw, turned)) = found else { return };
        if let Some(Entity { kind: Kind::Missile(missile), .. }) = self.entities.get(index)
            && self.data.item(missile.item.id).short_name() == "ender_pearl"
        {
            // The other side may lie where nothing moves, so it takes its owner along at once.
            let owner = missile.owner;
            self.remove_entity(index);
            self.visit(dim, |server| server.follow_pearl(owner, at, REST[0]));
            return;
        }
        if dim == self.world.dim {
            self.shift(index, at, passage);
            return;
        }
        let Some(sent) = self.send_entity(index, dim, at, yaw) else { return };
        let mut vehicle = 0;
        self.visit(dim, |server| {
            if let Some(entity) = server.entities.get_mut(sent) {
                let [x, y, z] = velocity;
                entity.velocity = if turned { [-z, y, x] } else { velocity };
                (entity.passage, vehicle) = (passage.clone(), entity.id);
            }
        });
        for rider in riders {
            if let Some(pid) = self.players.by_entity(rider) {
                let (own, pitch) = (self.players[pid].yaw, self.players[pid].pitch);
                self.players[pid].passage = passage.clone();
                self.journey(pid, dim, at, if turned { own + 90.0 } else { own }, pitch);
                self.chime(pid);
                self.visit(dim, |server| server.mount(rider, vehicle));
            } else if let Some(seat) = self.entities.by_id(rider)
                && let Some(sent) = self.send_entity(seat, dim, at, yaw)
            {
                self.visit(dim, |server| {
                    if let Some(id) = server.entities.get(sent).map(|entity| entity.id) {
                        server.mount(id, vehicle);
                    }
                });
            }
        }
    }

    /// Puts an entity somewhere else within its dimension, riders stay on it.
    fn shift(&mut self, index: usize, at: [f64; 3], passage: Passage) {
        let Some(mut entity) = self.entities.take(index) else { return };
        (entity.pos, entity.passage) = (at, passage);
        if let Kind::Mob(mob) = &mut entity.kind {
            mob.halt();
        }
        self.rehome(index, &mut entity);
        let packet = self.sync_packet(entity.id, entity.pos, entity.yaw, entity.pitch, false);
        self.tracker.emit(entity.cell, &packet);
        entity.relay = Relay::new(entity.pos, entity.yaw, entity.pitch, false);
        let riders = entity.riders.clone();
        self.entities.put(index, entity);
        for id in riders {
            let Some(pid) = self.players.by_entity(id) else { continue };
            let player = &mut self.players[pid];
            (player.pos, player.trail) = (at, [at; 3]);
        }
    }

    /// Something steps out of a portal in the Overworld now and then.
    pub fn haunt(&mut self, mut pos: BlockPos) {
        let rules = &self.level.rules;
        if !rules.spawn_mobs || !rules.spawn_monsters || self.rng.below(3) as i32 >= self.level.difficulty {
            return;
        }
        while self.world.portal_axis(pos).is_some() {
            pos.y -= 1;
        }
        if !self.data.has(self.world.block(pos), state_flags::SPAWNABLE) {
            return;
        }
        let at = [f64::from(pos.x) + 0.5, f64::from(pos.y) + 1.0, f64::from(pos.z) + 0.5];
        let Some(piglin) = species::by_name("zombified_piglin") else { return };
        if let Some(index) = self.spawn_mob(piglin, at, |_| {})
            && let Some(entity) = self.entities.get_mut(index)
        {
            entity.passage.rest = REST[1];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::Tables;
    use rc_data::Rng;

    fn lab(name: &str) -> Option<World> {
        let mut world = World::lab(crate::circuits::game_data()?, name);
        let obsidian = world.data.known.obsidian;
        for (x, y) in (0..4).flat_map(|x| (0..5).map(move |y| (x, y))) {
            if x % 3 == 0 || y % 4 == 0 {
                world.set(BlockPos::new(x, y, 0), obsidian);
            }
        }
        Some(world)
    }

    #[test]
    fn a_flame_opens_a_complete_frame() {
        let Some(mut world) = lab("frame") else { return };
        let tables = Tables::new(world.data);
        let mut rng = Rng::new(1);
        let inside = BlockPos::new(2, 2, 0);
        let gate = world.gate_around(inside).unwrap();
        assert_eq!(gate, Opening { axis: Axis::X, corner: BlockPos::new(1, 1, 0), width: 2, height: 3 });
        assert!(world.kindle(&tables, BlockPos::new(1, 1, 0)));
        world.calm(&tables, &mut rng);
        assert_eq!(world.portals.len(), 6);
        assert_eq!(world.gate_at(inside), Some(gate));

        // Corners do not matter, everything else does.
        world.place(BlockPos::new(0, 0, 0), 0);
        world.calm(&tables, &mut rng);
        assert_eq!(world.portals.len(), 6);
        world.place(BlockPos::new(0, 2, 0), 0);
        world.calm(&tables, &mut rng);
        assert_eq!(world.portals.len(), 0);
        assert!(world.gate_around(inside).is_none());
    }

    #[test]
    fn the_nearest_portal_is_the_way_out() {
        let Some(mut world) = lab("way_out") else { return };
        let tables = Tables::new(world.data);
        world.kindle(&tables, BlockPos::new(1, 1, 0));
        let gate = world.gate_at(BlockPos::new(1, 1, 0)).unwrap();
        // The test world has no chunks beyond its middle, so no other one can be built.
        assert_eq!(world.way_out(BlockPos::new(-3, 9, 3), Axis::Z, false), Some(Some(gate)));
        assert_eq!(world.way_out(BlockPos::new(200, 9, 3), Axis::Z, false), Some(None));
    }

    #[test]
    fn places_correspond() {
        let from = Opening { axis: Axis::X, corner: BlockPos::new(0, 10, 0), width: 2, height: 3 };
        let to = Opening { axis: Axis::Z, corner: BlockPos::new(100, 50, 100), width: 4, height: 3 };
        let (pos, turn) = to.matching(from, [1.0, 10.0, 0.75], (0.6, 1.8));
        assert!((pos[0] - 100.75).abs() < 1e-9 && (pos[1] - 50.0).abs() < 1e-9 && (pos[2] - 102.0).abs() < 1e-9);
        assert_eq!(turn, 90.0);
    }

    #[test]
    fn the_search_circles_outwards() {
        let all: Vec<_> = spiral(BlockPos::new(0, 0, 0), 2).map(|p| (p.x, p.z)).collect();
        assert_eq!(all[..6], [(0, 0), (1, 0), (1, 1), (0, 1), (-1, 1), (-1, 0)]);
        assert_eq!(all.len(), 25);
        assert!(all.iter().all(|(x, z)| x.abs() <= 2 && z.abs() <= 2));
    }
}
