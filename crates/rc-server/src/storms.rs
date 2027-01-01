//! Lightning: where it strikes during a thunderstorm and what it does to blocks and creatures.

use rc_protocol::BlockPos;
use rc_world::ChunkPos;

use crate::blocks::{Cut, FACES};
use crate::entity::Kind;
use crate::mobs::block_at;
use crate::motion::Aabb;
use crate::packets::{self, sound};
use crate::props::Prop;
use crate::server::Server;
use crate::world::TickKind;

/// One in this many chunks is struck per tick.
const RARE: u32 = 100_000;
/// How far a lightning rod attracts bolts
const ATTRACTION: i32 = 128;
/// Ticks a struck rod stays charged
const CHARGE: u64 = 8;
const DAMAGE: f32 = 5.0;
/// Ticks creatures burn after a strike
const BURNS: i32 = 160;
/// Electric sparks along an axis, or on scraped copper with -1
const SPARKS: i32 = 3002;

impl Server {
    /// Is it raining in this dimension, wherever the sky is open?
    pub fn pours(&self) -> bool {
        self.world.dim.has_weather() && self.level.rain > 0.2
    }

    /// Strikes somewhere in the loaded area from time to time as long as the thunderstorm lasts.
    pub fn tick_storm(&mut self) {
        if self.level.thunder * self.level.rain <= 0.9 {
            return;
        }
        for i in 0..self.simulated().len() {
            if self.rng.below(RARE) == 0 {
                let chunk = self.simulated()[i];
                self.strike_chunk(chunk);
            }
        }
    }

    fn strike_chunk(&mut self, chunk: ChunkPos) {
        let (x, z) = (chunk.x * 16 + self.rng.below(16) as i32, chunk.z * 16 + self.rng.below(16) as i32);
        let Some(top) = self.world.surface(x, z) else { return };
        let target = self.attracted(BlockPos::new(x, top, z));
        if self.world.rained_on(&self.tables, target) {
            let at = [f64::from(target.x) + 0.5, f64::from(target.y), f64::from(target.z) + 0.5];
            if self.set_trap(at) {
                // This bolt only looks dangerous.
                self.spawn_prop(Prop::Lightning, at, 0.0);
            } else {
                self.lightning(at);
            }
        }
    }

    /// Lightning prefers rods, then creatures under the open sky.
    fn attracted(&mut self, pos: BlockPos) -> BlockPos {
        if let Some(rod) = self.nearest_rod(pos) {
            return rod.offset(0, 1, 0);
        }
        let [x, y, z] = [pos.x, pos.y, pos.z].map(f64::from);
        let area = Aabb { min: [x - 3.0, y - 3.0, z - 3.0], max: [x + 4.0, y + 384.0, z + 4.0] };
        let mobs = self.mobs_near(area).into_iter().filter_map(|i| self.entities.get(i)).map(|e| e.pos);
        let players = self.players_near(area).into_iter().map(|pid| self.players[pid].pos);
        let open = |at: &BlockPos| self.world.surface(at.x, at.z).is_some_and(|top| top <= at.y);
        let exposed: Vec<BlockPos> = mobs.chain(players).map(block_at).filter(open).collect();
        if exposed.is_empty() { pos } else { exposed[self.rng.below(exposed.len() as u32) as usize] }
    }

    /// Nearest lightning rod with nothing above it
    fn nearest_rod(&self, pos: BlockPos) -> Option<BlockPos> {
        let rod = |state: u16| self.tables.rods.contains(self.data.block_of[usize::from(state)]);
        let (home, reach) = (ChunkPos::of(pos), ATTRACTION / 16);
        let mut found = Vec::new();
        for (dx, dz) in (-reach..=reach).flat_map(|x| (-reach..=reach).map(move |z| (x, z))) {
            let Some(live) = self.world.live(ChunkPos::new(home.x + dx, home.z + dz)) else { continue };
            if !live.chunk.sections.iter().any(|section| section.blocks.may_contain(rod)) {
                continue;
            }
            let corner = BlockPos::new(live.chunk.pos.x * 16, 0, live.chunk.pos.z * 16);
            let columns = (0..256).map(|i| (corner.x + i % 16, corner.z + i / 16));
            let tops = columns.map(|(x, z)| BlockPos::new(x, live.chunk.top_y(x, z) - 1, z));
            found.extend(tops.filter(|top| rod(live.chunk.get(top.x, top.y, top.z))));
        }
        let away = |rod: &BlockPos| (rod.x - pos.x).pow(2) + (rod.y - pos.y).pow(2) + (rod.z - pos.z).pow(2);
        found.into_iter().filter(|rod| away(rod) <= ATTRACTION.pow(2)).min_by_key(away)
    }

    /// A lightning bolt: it sets fires, charges rods, cleans copper and hurts or transforms everyone around
    /// it.
    pub fn lightning(&mut self, at: [f64; 3]) {
        if self.spawn_prop(Prop::Lightning, at, 0.0).is_none() {
            return;
        }
        self.world.vibrate(at, crate::vibrations::frequency::APPEAR, false);
        if self.level.difficulty >= 2 {
            let center = block_at(at);
            self.world.kindle(&self.tables, center);
            for _ in 0..4 {
                let [dx, dy, dz] = std::array::from_fn(|_| self.rng.below(3) as i32 - 1);
                self.world.kindle(&self.tables, center.offset(dx, dy, dz));
            }
        }
        let struck = block_at([at[0], at[1] - 1e-6, at[2]]);
        self.charge_rod(struck);
        self.clean_copper(struck);
        let area = Aabb { min: [at[0] - 3.0, at[1] - 3.0, at[2] - 3.0], max: [at[0] + 3.0, at[1] + 9.0, at[2] + 3.0] };
        for index in self.mobs_near(area) {
            self.electrify(index);
        }
        for pid in self.players_near(area) {
            self.hurt(pid, "lightning_bolt", DAMAGE, None);
            if let Some(player) = self.players.get_mut(pid).filter(|p| p.mode.mortal()) {
                player.ignite(BURNS);
            }
        }
    }

    fn charge_rod(&mut self, pos: BlockPos) {
        let state = self.world.block(pos);
        if !self.tables.rods.contains(self.data.block_of[usize::from(state)]) {
            return;
        }
        let facing = self.data.prop(state, "facing").and_then(|name| FACES.iter().position(|face| *face == name));
        let axis = [1, 2, 0][facing.unwrap_or(1) / 2];
        self.world.place(pos, self.data.with(state, "powered", "true"));
        self.world.schedule(pos, CHARGE, TickKind::Block);
        self.tracker.emit(ChunkPos::of(pos), &packets::level_event(SPARKS, pos, axis));
    }

    /// Struck copper loses its patina completely, copper around it here and there.
    fn clean_copper(&mut self, pos: BlockPos) {
        let block = self.world.block_id_at(pos);
        let waxed = matches!(self.tables.cuts[usize::from(block)], Some((_, Cut::Unwax)));
        let aged = self.tables.patina[usize::from(block)].is_some();
        if !waxed && !aged {
            return;
        }
        while aged && self.scrape(pos) {}
        for _ in 0..3 + self.rng.below(3) {
            let mut at = pos;
            for _ in 0..1 + self.rng.below(8) {
                let near = (0..10).find_map(|_| {
                    let [dx, dy, dz] = std::array::from_fn(|_| self.rng.below(3) as i32 - 1);
                    let near = at.offset(dx, dy, dz);
                    self.tables.patina[usize::from(self.world.block_id_at(near))].is_some().then_some(near)
                });
                let Some(near) = near else { break };
                self.scrape(near);
                self.tracker.emit(ChunkPos::of(near), &packets::level_event(SPARKS, near, -1));
                at = near;
            }
        }
    }

    /// Takes one level of patina off. `false` if there is none.
    fn scrape(&mut self, pos: BlockPos) -> bool {
        let Some((younger, Cut::Scrape)) = self.tables.cuts[usize::from(self.world.block_id_at(pos))] else {
            return false;
        };
        !self.world.transform(pos, younger).is_empty()
    }

    /// Lightning hits a creature. Some do not just get hurt.
    fn electrify(&mut self, index: usize) {
        let Some(Kind::Mob(mob)) = self.entities.get(index).map(|e| &e.kind) else { return };
        let other = match mob.species.name {
            "pig" => Some("zombified_piglin"),
            "villager" => Some("witch"),
            _ => None,
        };
        if let Some(other) = other.filter(|_| self.level.difficulty > 0) {
            self.convert(index, other);
            return;
        }
        let mut damage = DAMAGE;
        match mob.species.name {
            "mooshroom" => {
                let pos = self.entities.get(index).map_or([0.0; 3], |e| e.pos);
                self.sound("entity.mooshroom.convert", sound::NEUTRAL, pos, 2.0, 1.0);
                self.redraw(index, |mob| mob.look ^= 1);
                return;
            }
            "creeper" => self.redraw(index, |mob| mob.charged = true),
            "turtle" => damage = f32::MAX,
            _ => {}
        }
        self.hurt_mob(index, "lightning_bolt", damage, None);
        self.ignite_mob(index, BURNS);
    }

    /// Changes the appearance of a creature.
    fn redraw(&mut self, index: usize, change: impl FnOnce(&mut crate::mobs::Mob)) {
        let Some(entity) = self.entities.get_mut(index) else { return };
        if let Kind::Mob(mob) = &mut entity.kind {
            change(mob);
        }
        let (cell, meta) = (entity.cell, entity.metadata());
        self.tracker.emit(cell, &meta);
        self.world.touch(cell);
    }

    /// Replaces a creature with another one.
    fn convert(&mut self, index: usize, name: &str) {
        let Some(mut entity) = self.entities.take(index) else { return };
        let nothing = Kind::Item { stack: rc_world::ItemStack::EMPTY, delay: 0 };
        if let Kind::Mob(mut mob) = std::mem::replace(&mut entity.kind, nothing) {
            self.unleash(&entity, &mut mob.rope, true);
            self.reshape(entity.pos, &mob, name);
            entity.kind = Kind::Mob(mob);
        }
        self.entities.put(index, entity);
        self.remove_entity(index);
    }
}
