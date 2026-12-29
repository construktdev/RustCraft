//! Pistons: what they can move, how the blocks travel and what gets carried along.

use rc_data::Shove;
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::ChunkPos;
use rc_world::chunk::BlockEntity;
use rc_world::storage::state_from_nbt;

use crate::blocks::{FACES, opposite, step};
use crate::entity::Kind;
use crate::motion::Aabb;
use crate::redstone::{Part, state_nbt};
use crate::server::Server;
use crate::world::{Effect, Update, World, around};

/// More blocks than this are too heavy.
const LIMIT: usize = 12;
/// Actions of a piston: extend, retract and pull, retract and let go
const EXTEND: u8 = 0;
const PULL: u8 = 1;
const DROP: u8 = 2;
/// Blocks this far from the base never break under a piston even though they are not bedrock.
const HEAVY: [&str; 4] = ["obsidian", "crying_obsidian", "respawn_anchor", "reinforced_deepslate"];

/// A block on its way from one cell to the next
#[derive(Clone, Copy, Debug)]
pub struct Moving {
    /// What it becomes on arrival
    pub state: u16,
    /// Direction in which the piston looks
    pub facing: usize,
    pub extending: bool,
    /// The piston itself or its head
    pub source: bool,
    /// Half steps done, on arrival it is 2.
    pub steps: u8,
}

impl Moving {
    /// Direction of travel
    fn way(&self) -> usize {
        if self.extending { self.facing } else { opposite(self.facing) }
    }

    fn to_nbt(self, data: &rc_data::GameData) -> Compound {
        Compound::new()
            .with("blockState", state_nbt(data, self.state))
            .with("facing", self.facing as i32)
            .with("progress", Nbt::Float(f32::from(self.steps) / 2.0))
            .with("extending", self.extending)
            .with("source", self.source)
    }

    fn from_nbt(data: &rc_data::GameData, tag: &Compound) -> Option<Self> {
        let on = |key: &str| tag.int(key).is_some_and(|v| v != 0);
        Some(Self {
            state: state_from_nbt(data, tag.get("blockState")?)?,
            facing: (tag.int("facing")? as usize).min(5),
            extending: on("extending"),
            source: on("source"),
            steps: 0,
        })
    }
}

/// What a piston sets in motion
#[derive(Default)]
struct Load {
    /// Cells to be moved, nearest first
    pushed: Vec<BlockPos>,
    broken: Vec<BlockPos>,
}

/// One attempt to move blocks
struct Attempt<'a> {
    world: &'a World,
    piston: BlockPos,
    /// Direction of travel
    way: usize,
    load: Load,
}

impl Attempt<'_> {
    fn sticky(&self, state: u16) -> bool {
        matches!(self.world.data.block(state).short_name(), "slime_block" | "honey_block")
    }

    /// Slime and honey carry everything along except each other.
    fn sticks(&self, a: u16, b: u16) -> bool {
        let other = self.world.data.block_of[usize::from(a)] != self.world.data.block_of[usize::from(b)];
        (self.sticky(a) || self.sticky(b)) && !(self.sticky(a) && self.sticky(b) && other)
    }

    fn movable(&self, pos: BlockPos, breaks: bool, side: usize) -> bool {
        self.world.movable(self.world.block(pos), pos, self.way, breaks, side)
    }

    /// Gathers everything that moves together with the block at `start`. `false` if something is in the way.
    fn gather(&mut self, start: BlockPos, side: usize) -> bool {
        let world = self.world;
        let mut state = world.block(start);
        let known = |load: &Load, pos: BlockPos| load.pushed.iter().position(|p| *p == pos);
        if world.data.is_air(state)
            || !self.movable(start, false, side)
            || start == self.piston
            || known(&self.load, start).is_some()
        {
            return true;
        }
        // Sticky blocks also pull what is behind them.
        let back = opposite(self.way);
        let mut line = 1;
        if line + self.load.pushed.len() > LIMIT {
            return false;
        }
        while self.sticky(state) {
            let behind = start.offset_by(back, line as i32);
            let next = world.block(behind);
            if world.data.is_air(next)
                || !self.sticks(state, next)
                || !self.movable(behind, false, back)
                || behind == self.piston
            {
                break;
            }
            state = next;
            line += 1;
            if line + self.load.pushed.len() > LIMIT {
                return false;
            }
        }
        let mut added = 0;
        for i in (0..line).rev() {
            self.load.pushed.push(start.offset_by(back, i as i32));
            added += 1;
        }
        for ahead in 1.. {
            let pos = start.offset_by(self.way, ahead);
            if let Some(met) = known(&self.load, pos) {
                // The new line joins an existing one and has to come before the rest of it.
                let new = self.load.pushed.split_off(self.load.pushed.len() - added);
                let rest = self.load.pushed.split_off(met);
                self.load.pushed.extend(new);
                self.load.pushed.extend(rest);
                return (0..=met + added).all(|i| {
                    let Some(pos) = self.load.pushed.get(i).copied() else { return true };
                    !self.sticky(world.block(pos)) || self.branch(pos)
                });
            }
            let next = world.block(pos);
            if world.data.is_air(next) {
                return true;
            }
            if !self.movable(pos, true, self.way) || pos == self.piston {
                return false;
            }
            if world.data.shove[usize::from(next)] == Shove::Pops {
                self.load.broken.push(pos);
                return true;
            }
            if self.load.pushed.len() >= LIMIT {
                return false;
            }
            self.load.pushed.push(pos);
            added += 1;
        }
        true
    }

    /// Everything stuck to the sides of a sticky block
    fn branch(&mut self, pos: BlockPos) -> bool {
        let state = self.world.block(pos);
        let along = self.way / 2;
        [0, 1, 2, 3, 4, 5].into_iter().filter(|face| face / 2 != along).all(|face| {
            let side = step(pos, face);
            !self.sticks(self.world.block(side), state) || self.gather(side, face)
        })
    }
}

impl World {
    /// Can a piston move this block? `side` is where it is held, `breaks` whether it may break.
    fn movable(&self, state: u16, pos: BlockPos, way: usize, breaks: bool, side: usize) -> bool {
        let data = self.data;
        if !self.dim.holds(pos.y) || self.get(pos).is_none() {
            return false;
        }
        if data.is_air(state) {
            return true;
        }
        let block = data.block(state);
        let leaves = way == 0 && pos.y == self.dim.min_y() || way == 1 && pos.y == self.dim.max_y() - 1;
        if leaves || HEAVY.contains(&block.short_name()) || self.get(step(pos, way)).is_none() {
            return false;
        }
        if self.part(state) == Part::Piston {
            return !self.flag(state, "extended");
        }
        if data.hardness[usize::from(state)] < 0.0 {
            return false;
        }
        match data.shove[usize::from(state)] {
            Shove::Stays => false,
            Shove::Pops => breaks,
            Shove::PushOnly => way == side,
            Shove::Moves => block.block_entity < 0,
        }
    }

    fn load_of(&self, piston: BlockPos, facing: usize, extending: bool) -> Option<Load> {
        let way = if extending { facing } else { opposite(facing) };
        let start = piston.offset_by(facing, if extending { 1 } else { 2 });
        let mut attempt = Attempt { world: self, piston, way, load: Load::default() };
        let state = self.block(start);
        if !attempt.movable(start, false, facing) {
            let breaks = extending && self.data.shove[usize::from(state)] == Shove::Pops;
            attempt.load.broken.push(start);
            return breaks.then_some(attempt.load);
        }
        if !attempt.gather(start, way) {
            return None;
        }
        let mut i = 0;
        while let Some(pos) = attempt.load.pushed.get(i).copied() {
            if attempt.sticky(self.block(pos)) && !attempt.branch(pos) {
                return None;
            }
            i += 1;
        }
        Some(attempt.load)
    }

    /// Pistons also react to signals that would reach a block on top of them.
    fn piston_powered(&self, pos: BlockPos, facing: usize) -> bool {
        let above = step(pos, 1);
        (0..6).any(|way| way != facing && self.signal(step(pos, way), way) > 0)
            || (1..6).any(|way| self.signal(step(above, way), way) > 0)
    }

    /// Extends or retracts a piston if its signal calls for it.
    pub fn check_piston(&mut self, pos: BlockPos, state: u16) {
        let (facing, extended) = (self.facing(state), self.flag(state, "extended"));
        let on = self.piston_powered(pos, facing);
        let block = self.data.block_of[usize::from(state)];
        if on && !extended {
            if self.load_of(pos, facing, true).is_some() {
                self.push_event((pos, EXTEND, facing as u8, block));
            }
        } else if !on && extended {
            // A very short pulse leaves the block behind.
            let ahead = pos.offset_by(facing, 2);
            let early = self
                .moving
                .get(&ahead)
                .is_some_and(|m| m.facing == facing && m.extending && (m.steps < 2 || self.handling));
            self.push_event((pos, if early { DROP } else { PULL }, facing as u8, block));
        }
    }

    fn push_event(&mut self, event: (BlockPos, u8, u8, u16)) {
        if !self.block_events.contains(&event) {
            self.block_events.push_back(event);
        }
    }

    /// Lets pistons move that decided to do so in this tick. `settle` runs after each of them.
    pub fn run_block_events(&mut self, mut settle: impl FnMut(&mut Self)) {
        self.handling = true;
        while let Some((pos, action, facing, block)) = self.block_events.pop_front() {
            if self.block_id_at(pos) == block && self.move_piston(pos, action, usize::from(facing)) {
                self.effects.push(Effect::Event(pos, action, facing, block));
            }
            settle(self);
        }
        self.handling = false;
    }

    fn move_piston(&mut self, pos: BlockPos, action: u8, facing: usize) -> bool {
        let state = self.block(pos);
        let on = self.piston_powered(pos, facing);
        if on && action != EXTEND {
            self.set(pos, self.flagged(state, "extended", true));
            return false;
        }
        if !on && action == EXTEND {
            return false;
        }
        let front = step(pos, facing);
        if action == EXTEND {
            if !self.shift(pos, facing, true) {
                return false;
            }
            let extended = self.flagged(state, "extended", true);
            self.set(pos, extended);
            self.effects.push(Effect::Sound(pos, "block.piston.extend", 0.5, 0.7));
            return true;
        }
        if self.moving.contains_key(&front) {
            self.finish_moving(front, true);
        }
        let sticky = self.data.block(state).short_name() == "sticky_piston";
        self.start_moving(
            pos,
            Moving { state: self.flagged(state, "extended", false), facing, extending: false, source: true, steps: 0 },
            sticky,
        );
        self.fresh.extend(around(pos).map(Update::Near));
        if sticky {
            let ahead = pos.offset_by(facing, 2);
            let arriving = self.moving.get(&ahead).is_some_and(|m| m.facing == facing && m.extending);
            if arriving {
                self.finish_moving(ahead, true);
            } else {
                let there = self.block(ahead);
                let holds = action == PULL
                    && !self.data.is_air(there)
                    && self.movable(there, ahead, opposite(facing), false, facing)
                    && (self.data.shove[usize::from(there)] == Shove::Moves || self.part(there) == Part::Piston);
                if holds {
                    self.shift(pos, facing, false);
                }
            }
        }
        if self.part_at(front) == Part::PistonHead {
            self.place(front, 0);
        }
        self.effects.push(Effect::Sound(pos, "block.piston.contract", 0.5, 0.65));
        true
    }

    fn start_moving(&mut self, pos: BlockPos, moving: Moving, sticky: bool) {
        let data = self.data;
        let Some(base) = data.parse_state("moving_piston") else { return };
        let kind = if sticky { "sticky" } else { "normal" };
        self.set(pos, data.with(data.with(base, "facing", FACES[moving.facing]), "type", kind));
        self.set_entity(pos, BlockEntity::Other(moving.to_nbt(data)));
        self.moving.insert(pos, moving);
    }

    /// Moves everything in front of the piston by one block. `false` if that is impossible.
    fn shift(&mut self, pos: BlockPos, facing: usize, extending: bool) -> bool {
        let data = self.data;
        let front = step(pos, facing);
        if !extending && self.part_at(front) == Part::PistonHead {
            self.set(front, 0);
        }
        let Some(load) = self.load_of(pos, facing, extending) else { return false };
        let way = if extending { facing } else { opposite(facing) };
        for at in load.broken.iter().rev() {
            // Its loot is rolled as soon as the update loop comes to it.
            self.shattered.push((*at, self.block(*at), self.entity(*at).cloned()));
            self.set(*at, 0);
        }
        let states: Vec<u16> = load.pushed.iter().map(|at| self.block(*at)).collect();
        let mut left: Vec<BlockPos> = load.pushed.clone();
        for (at, state) in load.pushed.iter().zip(&states).rev() {
            let target = step(*at, way);
            left.retain(|cell| *cell != target);
            self.start_moving(target, Moving { state: *state, facing, extending, source: false, steps: 0 }, false);
        }
        if extending {
            let sticky = data.block(self.block(pos)).short_name() == "sticky_piston";
            left.retain(|cell| *cell != front);
            if let Some(head) = data.parse_state("piston_head") {
                let head = data.with(head, "facing", FACES[facing]);
                let state = data.with(head, "type", if sticky { "sticky" } else { "normal" });
                self.start_moving(front, Moving { state, facing, extending: true, source: true, steps: 0 }, sticky);
            }
        }
        for at in &left {
            self.set(*at, 0);
        }
        // What was there before told nobody that it is gone.
        for at in load.broken.iter().rev().chain(load.pushed.iter().rev()) {
            self.fresh.extend(around(*at).map(Update::Near));
        }
        if extending {
            self.fresh.extend(around(front).map(Update::Near));
        }
        true
    }

    /// Puts a moving block down at its destination.
    pub fn finish_moving(&mut self, pos: BlockPos, cut: bool) {
        let Some(moving) = self.moving.remove(&pos) else { return };
        if self.part_at(pos) != Part::MovingPiston {
            return;
        }
        // Cut short, the head disappears and only the base stays.
        let state = if cut && moving.source { 0 } else { moving.state };
        self.place(pos, self.flagged(state, "waterlogged", false));
        self.fresh.push(Update::Near(pos));
        if self.part(state) == Part::Observer {
            self.notice(pos, state);
        }
    }

    /// Blocks that are moving, in a fixed order
    pub fn travelers(&self) -> Vec<BlockPos> {
        let mut cells: Vec<BlockPos> = self.moving.keys().copied().collect();
        cells.sort_unstable_by_key(|pos| (pos.y, pos.x, pos.z));
        cells
    }

    /// Moves a block on by half a block or puts it down if it has arrived.
    pub fn travel(&mut self, pos: BlockPos) -> Option<Moving> {
        let moving = self.moving.get_mut(&pos)?;
        if moving.steps >= 2 {
            self.finish_moving(pos, false);
            return None;
        }
        moving.steps += 1;
        Some(*moving)
    }

    /// Resumes blocks that were moving when their chunk was saved.
    pub fn resume_moving(&mut self, chunk: ChunkPos) {
        let Some(live) = self.live(chunk) else { return };
        let mut found = Vec::new();
        for (key, entity) in &live.chunk.block_entities {
            let pos = live.chunk.entity_pos(*key);
            if let BlockEntity::Other(tag) = entity
                && self.part_at(pos) == Part::MovingPiston
            {
                found.extend(Moving::from_nbt(self.data, tag).map(|moving| (pos, moving)));
            }
        }
        self.moving.extend(found);
    }

    /// A piston without its base breaks, a base without its head too.
    pub fn lose_base(&mut self, pos: BlockPos, old: u16, new: u16) {
        let front = step(pos, self.facing(old));
        let head = self.block(front);
        let own = self.part(head) == Part::PistonHead && self.facing(head) == self.facing(old);
        if self.flag(old, "extended") && self.part(new) != Part::MovingPiston && own {
            self.place(front, 0);
        }
    }

    pub fn lose_head(&mut self, pos: BlockPos, old: u16, new: u16) {
        let behind = step(pos, opposite(self.facing(old)));
        let base = self.block(behind);
        let own =
            self.part(base) == Part::Piston && self.flag(base, "extended") && self.facing(base) == self.facing(old);
        // While retracting, the base is already a moving block.
        if own && self.data.is_air(new) {
            self.shattered.push((behind, base, None));
            self.place(behind, 0);
        }
    }
}

impl Server {
    /// Moves blocks on their way by half a block and takes along who is in the way.
    pub fn tick_pistons(&mut self) {
        if self.world.moving.is_empty() {
            return;
        }
        let mut carried = Vec::new();
        for pos in self.world.travelers() {
            if !self.world.is_loaded(ChunkPos::of(pos)) {
                self.world.moving.remove(&pos);
                continue;
            }
            if let Some(moving) = self.world.travel(pos) {
                self.carry_along(pos, moving, &mut carried);
            }
        }
    }

    /// Pushes everyone out of the way of a moving block, each of them only once per tick and direction.
    fn carry_along(&mut self, pos: BlockPos, moving: Moving, carried: &mut Vec<(i32, usize)>) {
        let data = self.data;
        let way = moving.way();
        let (axis, sign) = ([1, 1, 2, 2, 0, 0][way], if way % 2 == 1 { 1.0 } else { -1.0 });
        let corner = [pos.x, pos.y, pos.z].map(f64::from);
        // A block arrives from the previous cell: one whole step away before the first half step.
        let behind = 1.0 - f64::from(moving.steps - 1) / 2.0;
        let shapes: Vec<[f32; 6]> = match () {
            () if moving.source && !moving.extending => Vec::new(),
            () => data.collision(moving.state).to_vec(),
        };
        let name = data.block(moving.state).short_name();
        let (bouncy, sweet) = (name == "slime_block", name == "honey_block");
        for shape in shapes {
            let mut area = Aabb {
                min: std::array::from_fn(|i| corner[i] + f64::from(shape[i])),
                max: std::array::from_fn(|i| corner[i] + f64::from(shape[i + 3])),
            };
            area.min[axis] -= sign * behind;
            area.max[axis] -= sign * behind;
            let start = area;
            let edge = if sign > 0.0 { area.max[axis] } else { area.min[axis] } + sign * 0.5;
            if sign > 0.0 {
                area.max[axis] += 0.5
            } else {
                area.min[axis] -= 0.5
            }
            let depth = |body: Aabb| if sign > 0.0 { edge - body.min[axis] } else { body.max[axis] - edge };
            let mut on_top = start;
            (on_top.min[1], on_top.max[1]) = (start.max[1] - 1e-3, start.max[1] + 0.1);
            let rides = |body: Aabb| sweet && axis != 1 && on_top.touches(&body);
            let touched = |body: Aabb| area.touches(&body) || rides(body);
            let push = |body: Aabb| {
                let mut by = [0.0; 3];
                by[axis] = sign * if area.touches(&body) { (depth(body) + 0.01).clamp(0.0, 0.51) } else { 0.5 };
                by
            };
            for (cell, index) in self.bodies_near(area.grown([0.1; 3])) {
                let Some(entity) = self.entities.get(index) else { continue };
                let body = entity.body();
                if !touched(body) || entity.vehicle.is_some() || carried.contains(&(entity.id, way)) {
                    continue;
                }
                if matches!(&entity.kind, Kind::Prop(prop) if prop.fixed()) {
                    continue;
                }
                carried.push((entity.id, way));
                let moved = self.world.sweep(body, push(body));
                let Some(mut entity) = self.entities.take(index) else { continue };
                entity.set_resting(false);
                entity.pos = std::array::from_fn(|i| entity.pos[i] + moved[i]);
                if bouncy {
                    entity.velocity[axis] = sign;
                }
                self.rehome(index, &mut entity);
                self.world.touch(cell);
                self.entities.put(index, entity);
                self.relay_entity(index);
            }
            for pid in self.players_near(area.grown([0.1; 3])) {
                let player = &mut self.players[pid];
                // Their own client moves them, the server only has to believe it.
                if touched(player.body()) {
                    player.budget += if bouncy { 30.0 } else { 4.0 };
                    player.pushed = self.world.tick;
                }
            }
        }
    }
}
