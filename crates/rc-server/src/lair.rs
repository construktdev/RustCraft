//! The fight on the main island of the End: the dragon, its crystals, the exit and its return.

use rc_protocol::{BlockPos, Compound, Nbt, Text, Uuid};
use rc_world::worldgen::{Pillar, gateway_order};
use rc_world::{ChunkPos, Dim};

use rc_data::Rng;

use crate::combat::Blame;
use crate::dragon::Phase;
use crate::entity::{Entity, Kind};
use crate::mobs::distance;
use crate::motion::Aabb;
use crate::packets::{self, boss_bar};
use crate::props::{Prop, Shard};
use crate::raid::{Bar, fresh_id};
use crate::server::Server;
use crate::species;
use crate::tame::{uuid_from, uuid_nbt};
use crate::view::square;
use crate::world::{Pid, World};

/// Where the dragon appears and at which the beams aim
const NEST: BlockPos = BlockPos::new(0, 128, 0);
/// Distance from the nest up to which someone takes part in the fight
const ARENA: f64 = 192.0;
/// Chunks around the middle that stay awake during the fight
const AWAKE: i32 = 8;
/// Ticks without the dragon after which it is considered lost
const LOST: i32 = 1200;
/// Height and distance of the gateways
const GATEWAY: (i32, f64) = (75, 96.0);
/// Ticks for raising one pillar
const RAISE: i32 = 40;

/// How far the return of the dragon has progressed
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Start,
    Preparing,
    Pillars,
    Dragon,
}

impl Stage {
    const ALL: [(Self, &'static str); 4] = [
        (Self::Start, "start"),
        (Self::Preparing, "preparing_to_summon_pillars"),
        (Self::Pillars, "summoning_pillars"),
        (Self::Dragon, "summoning_dragon"),
    ];
}

/// State of the fight
#[derive(Default)]
pub struct Lair {
    /// The island was already searched for traces of earlier fights.
    scanned: bool,
    slain: bool,
    /// The dragon was defeated at least once.
    before: bool,
    stage: Option<Stage>,
    time: i32,
    dragon: Option<Uuid>,
    /// Middle of the exit
    exit: Option<BlockPos>,
    /// Gateways that are still to come, the next one last
    gateways: Option<Vec<i32>>,
    /// Crystals that call the dragon back
    offering: Vec<Uuid>,
    crystals: i32,
    unseen: i32,
    clock: i32,
    share: f32,
    bar: Option<Bar>,
    audience: bool,
    /// The chunks of the arena are being kept awake.
    awake: bool,
}

impl Lair {
    pub fn store(&self) -> Compound {
        let mut tag = Compound::new()
            .with("needs_state_scanning", !self.scanned)
            .with("dragon_killed", self.slain)
            .with("previously_killed", self.before)
            .with("respawn_time", self.time)
            .with("respawn_crystals", Nbt::List(self.offering.iter().map(|id| uuid_nbt(*id)).collect()));
        if let Some((_, name)) = Stage::ALL.iter().find(|(stage, _)| Some(*stage) == self.stage) {
            tag.put("respawn_stage", *name);
        }
        if let Some(dragon) = self.dragon {
            tag.put("dragon_uuid", uuid_nbt(dragon));
        }
        if let Some(pos) = self.exit {
            tag.put("exit_portal_location", Nbt::IntArray(vec![pos.x, pos.y, pos.z]));
        }
        if let Some(gateways) = &self.gateways {
            tag.put("gateways", Nbt::IntArray(gateways.clone()));
        }
        tag
    }

    pub fn restore(tag: &Compound) -> Self {
        let on = |key: &str| tag.int(key).unwrap_or(0) != 0;
        let ints = |key: &str| match tag.get(key) {
            Some(Nbt::IntArray(values)) => Some(values.clone()),
            _ => None,
        };
        let stage = tag.string("respawn_stage");
        Self {
            scanned: tag.int("needs_state_scanning") == Some(0),
            slain: on("dragon_killed"),
            before: on("previously_killed"),
            stage: Stage::ALL.iter().find(|(_, name)| Some(*name) == stage).map(|(stage, _)| *stage),
            time: tag.int("respawn_time").unwrap_or(0) as i32,
            dragon: uuid_from(tag.get("dragon_uuid")),
            exit: ints("exit_portal_location")
                .and_then(|at| Some(BlockPos::new(*at.first()?, *at.get(1)?, *at.get(2)?))),
            gateways: ints("gateways"),
            offering: tag
                .list("respawn_crystals")
                .unwrap_or_default()
                .iter()
                .filter_map(|id| uuid_from(Some(id)))
                .collect(),
            share: 1.0,
            ..Self::default()
        }
    }
}

impl World {
    /// Builds the podium that shows the way out. With an active portal it is the exit.
    pub fn build_podium(&mut self, middle: BlockPos, active: bool, rng: &mut Rng) {
        let state = |name: &str| self.data.parse_state(name).unwrap_or(0);
        let (stone, portal, torch) = (state("end_stone"), state("end_portal"), state("wall_torch"));
        let bedrock = self.data.known.bedrock;
        for y in -1..=32 {
            for (x, z) in (-4..=4).flat_map(|x| (-4..=4).map(move |z| (x, z))) {
                let away = f64::from(x * x + y * y + z * z).sqrt();
                if away >= 3.5 {
                    continue;
                }
                let inside = away < 2.5;
                let (state, gentle) = match (y, inside) {
                    (-1, true) | (0, false) => (bedrock, false),
                    (-1, false) => (stone, true),
                    (0, true) => (if active { portal } else { 0 }, true),
                    _ => (0, true),
                };
                let pos = middle.offset(x, y, z);
                if self.block(pos) != state {
                    if active && gentle {
                        self.demolish(pos, rng);
                    }
                    self.place(pos, state);
                }
            }
        }
        for y in 0..4 {
            self.place(middle.offset(0, y, 0), bedrock);
        }
        for (x, z, side) in [(0, -1, "north"), (0, 1, "south"), (-1, 0, "west"), (1, 0, "east")] {
            self.place(middle.offset(x, 2, z), self.data.with(torch, "facing", side));
        }
    }

    /// Looks for a podium in the middle of the island.
    fn find_podium(&self) -> Option<BlockPos> {
        let bedrock = |pos: BlockPos| self.block(pos) == self.data.known.bedrock;
        let top = self.crown(0, 0, true);
        (self.dim.min_y()..=top.y).rev().map(|y| BlockPos::new(0, y, 0)).find(|pos| {
            (0..4).all(|y| bedrock(pos.offset(0, y, 0)))
                && [(3, 0), (-3, 0), (0, 3), (0, -3)].iter().all(|(x, z)| bedrock(pos.offset(*x, 0, *z)))
        })
    }

    /// Raises a pillar in its original form.
    fn raise(&mut self, pillar: Pillar) {
        for (pos, solid) in pillar.blocks() {
            self.place(pos, if solid { self.data.known.obsidian } else { 0 });
        }
        let bars = self.data.parse_state("iron_bars").unwrap_or(0);
        for (pos, sides) in pillar.cage() {
            let names = ["north", "south", "west", "east"];
            let state = names
                .iter()
                .zip(sides)
                .fold(bars, |state, (name, on)| self.data.with(state, name, if on { "true" } else { "false" }));
            self.place(pos, state);
        }
        let foot = BlockPos::new(pillar.x, pillar.height, pillar.z);
        self.place(foot, self.data.known.bedrock);
        self.place(foot.offset(0, 1, 0), self.data.parse_state("fire").unwrap_or(0));
    }
}

fn is_dragon(entity: &Entity) -> bool {
    matches!(&entity.kind, Kind::Mob(mob) if mob.species.name == "ender_dragon")
}

/// Everything above and below the top of a pillar
fn column(pillar: &Pillar) -> Aabb {
    let [x, z, r] = [pillar.x, pillar.z, pillar.radius].map(f64::from);
    Aabb { min: [x - r, -2048.0, z - r], max: [x + r, 2048.0, z + r] }
}

impl Server {
    // ---- What the dragon needs to know -----------------------------------------------

    pub fn is_our_dragon(&self, id: Uuid) -> bool {
        self.world.dim == Dim::End && self.lair.dragon == Some(id)
    }

    /// Crystals that are still standing, as far as this dragon is concerned
    pub fn crystals_of(&self, id: Uuid) -> i32 {
        if self.is_our_dragon(id) { self.lair.crystals } else { 0 }
    }

    /// Has the dragon never been defeated before?
    pub fn first_dragon(&self, id: Uuid) -> bool {
        self.is_our_dragon(id) && !self.lair.before
    }

    pub fn report_dragon(&mut self, id: Uuid, share: f32) {
        if self.is_our_dragon(id) {
            (self.lair.share, self.lair.unseen) = (share, 0);
        }
    }

    /// The dragon is dead: the exit opens, and a gateway leads to the outer islands.
    pub fn dragon_slain(&mut self, id: Uuid) {
        if !self.is_our_dragon(id) {
            return;
        }
        self.open_exit(true);
        let seed = self.level.seed;
        if let Some(next) = self.lair.gateways.get_or_insert_with(|| gateway_order(seed)).pop() {
            use std::f64::consts::PI;
            let (sin, cos) = (2.0 * (-PI + PI / 20.0 * f64::from(next))).sin_cos();
            let [x, z] = [cos, sin].map(|v| (GATEWAY.1 * v).floor() as i32);
            let pos = BlockPos::new(x, GATEWAY.0, z);
            self.tracker.emit(ChunkPos::of(pos), &packets::level_event(3000, pos, 0));
            self.world.build_gateway(pos, None);
        }
        if !self.lair.before
            && let Some(egg) = self.data.parse_state("dragon_egg")
        {
            let top = self.world.crown(0, 0, true);
            self.world.place(top, egg);
        }
        (self.lair.before, self.lair.slain, self.lair.share) = (true, true, 0.0);
    }

    // ---- The fight -------------------------------------------------------------------

    /// One tick of the fight. Only called in the End.
    pub fn tick_lair(&mut self) {
        self.lair.clock = self.lair.clock.wrapping_add(1);
        let clock = self.lair.clock;
        if clock % 20 == 1 {
            let near = |p: &crate::player::Player| p.alive() && distance(p.pos, [0.0, 128.0, 0.0]) < ARENA;
            self.lair.audience = self.players.locals().any(|(_, p)| near(p));
        }
        if clock % 10 == 1 {
            self.show_dragon();
        }
        self.keep_awake(self.lair.audience);
        if !self.lair.audience || !self.world.gather(BlockPos::new(8, 64, 8), AWAKE * 16) {
            return;
        }
        if !self.lair.scanned {
            self.scan_island();
            self.lair.scanned = true;
        }
        if self.lair.stage.is_some() {
            let offering: Vec<usize> =
                self.entities.iter().filter(|(_, e)| self.lair.offering.contains(&e.uuid)).map(|(i, _)| i).collect();
            if offering.is_empty() {
                self.abort_return();
                return;
            }
            let time = self.lair.time;
            self.lair.time += 1;
            self.advance_return(&offering, time);
        }
        if self.lair.slain {
            return;
        }
        self.lair.unseen += 1;
        if self.lair.dragon.is_none() || self.lair.unseen >= LOST {
            let known = self.entities.iter().find(|(_, e)| is_dragon(e)).map(|(_, e)| e.uuid);
            match known {
                Some(id) => self.lair.dragon = Some(id),
                None => self.hatch(),
            }
            self.lair.unseen = 0;
        }
        if clock % 100 == 0 {
            self.count_crystals();
        }
    }

    fn show_dragon(&mut self) {
        if self.lair.slain && self.lair.bar.is_none() {
            return;
        }
        let mut bar = self.lair.bar.take().unwrap_or_else(|| Bar::dread(fresh_id()));
        if self.lair.slain {
            self.hide_bar(&mut bar);
            return;
        }
        let title = Text::translate("entity.minecraft.ender_dragon", Vec::new());
        let near = |p: &crate::player::Player| p.alive() && distance(p.pos, [0.0, 128.0, 0.0]) < ARENA;
        self.show_bar(&mut bar, &title, self.lair.share.clamp(0.0, 1.0), boss_bar::PINK, near);
        self.lair.bar = Some(bar);
    }

    /// Keeps the arena awake as long as someone takes part, so that the dragon can circle all of it.
    fn keep_awake(&mut self, on: bool) {
        if self.lair.awake == on {
            return;
        }
        self.lair.awake = on;
        for pos in square(ChunkPos::new(0, 0), AWAKE + 1) {
            if on {
                self.world.retain(pos);
                self.world.simulate(pos, 1);
            } else {
                self.world.release(pos);
                self.world.simulate(pos, -1);
            }
        }
    }

    /// Finds out from the island what happened there so far.
    fn scan_island(&mut self) {
        let near = |pos: &&BlockPos| pos.x.abs() <= 136 && pos.z.abs() <= 136;
        let portal = self.world.rifts.iter().filter(|(_, rift)| !rift.gateway).map(|(pos, _)| pos).find(near);
        let open = portal.map(|pos| BlockPos::new(0, pos.y, 0));
        self.lair.before = open.is_some();
        self.lair.exit = self.lair.exit.or(open).or_else(|| self.world.find_podium());
        if self.lair.exit.is_none() {
            self.open_exit(false);
        }
        let dragon = self.entities.iter().find(|(_, e)| is_dragon(e)).map(|(index, e)| (index, e.uuid));
        self.lair.slain = dragon.is_none() && self.lair.before;
        self.lair.dragon = dragon.map(|(_, id)| id);
        if let Some((index, _)) = dragon.filter(|_| !self.lair.before) {
            self.remove_entity(index);
            self.lair.dragon = None;
        }
    }

    /// Places the podium. Without a known place it goes to the middle of the island.
    fn open_exit(&mut self, active: bool) {
        let place = self.lair.exit.unwrap_or_else(|| {
            let mut pos = self.world.crown(0, 0, false).offset(0, -1, 0);
            while self.world.block(pos) == self.data.known.bedrock && pos.y > 63 {
                pos = pos.offset(0, -1, 0);
            }
            BlockPos::new(0, pos.y.max(self.world.dim.min_y() + 1), 0)
        });
        self.lair.exit = Some(place);
        self.world.build_podium(place, active, &mut self.rng);
    }

    /// A new dragon appears high above the island.
    fn hatch(&mut self) {
        let Some(species) = species::by_name("ender_dragon") else { return };
        let index = self.spawn_mob(species, [0.0, 128.0, 0.0], |mob| {
            mob.craft.drake = Some(Box::default());
            if let Some(drake) = &mut mob.craft.drake {
                drake.phase = Phase::Holding;
            }
        });
        if let Some(entity) = index.and_then(|index| self.entities.get(index)) {
            (self.lair.dragon, self.lair.share) = (Some(entity.uuid), 1.0);
        }
    }

    // ---- Crystals --------------------------------------------------------------------

    /// Crystals whose body touches this area, no matter how large it is
    pub fn crystals_in(&self, area: Aabb) -> Vec<usize> {
        let (low, high) =
            (ChunkPos::at(area.min[0] - 1.0, area.min[2] - 1.0), ChunkPos::at(area.max[0] + 1.0, area.max[2] + 1.0));
        let cells = (low.z..=high.z).flat_map(|z| (low.x..=high.x).map(move |x| ChunkPos::new(x, z)));
        let near = cells.flat_map(|cell| self.tracker.entities(cell).iter().copied());
        near.filter(|index| {
            self.entities.get(*index).is_some_and(|e| {
                matches!(&e.kind, Kind::Prop(prop) if matches!(**prop, Prop::Crystal(_))) && e.body().touches(&area)
            })
        })
        .collect()
    }

    fn count_crystals(&mut self) {
        let pillars = Pillar::all(self.level.seed);
        self.lair.crystals = pillars.iter().map(|pillar| self.crystals_in(column(pillar)).len() as i32).sum();
    }

    /// Changes a crystal and shows it to everyone.
    fn set_crystal(&mut self, index: usize, change: impl FnOnce(&mut Shard)) {
        let Some(entity) = self.entities.get_mut(index) else { return };
        if let Kind::Prop(prop) = &mut entity.kind
            && let Prop::Crystal(shard) = &mut **prop
        {
            change(shard);
        }
        let (cell, meta) = (entity.cell, entity.metadata());
        self.tracker.emit(cell, &meta);
        self.world.touch(cell);
    }

    /// A crystal burst.
    pub fn crystal_broken(&mut self, crystal: i32, id: Uuid, at: [f64; 3], by: Option<Pid>) {
        if self.world.dim != Dim::End {
            return;
        }
        if self.lair.stage.is_some() && self.lair.offering.contains(&id) {
            self.abort_return();
            return;
        }
        self.count_crystals();
        let Some(dragon) = self.lair.dragon else { return };
        let index = self.entities.iter().find(|(_, e)| e.uuid == dragon).map(|(index, _)| index);
        if let Some(index) = index {
            self.enrage(index, crystal, at, by);
        }
    }

    // ---- The return ------------------------------------------------------------------

    /// A crystal was placed. If there is one on every side of the exit the dragon returns.
    pub fn call_dragon(&mut self) {
        if self.world.dim != Dim::End || !self.lair.slain || self.lair.stage.is_some() {
            return;
        }
        if self.lair.exit.is_none() {
            self.lair.exit = self.world.find_podium();
        }
        if self.lair.exit.is_none() {
            self.open_exit(true);
        }
        let Some(exit) = self.lair.exit else { return };
        let mut offering = Vec::new();
        for (x, z) in [(0, -3), (3, 0), (0, 3), (-3, 0)] {
            let min = [exit.x + x, exit.y + 1, exit.z + z].map(f64::from);
            let found = self.crystals_in(Aabb { min, max: min.map(|v| v + 1.0) });
            if found.is_empty() {
                return;
            }
            offering.extend(found.into_iter().filter_map(|index| Some(self.entities.get(index)?.uuid)));
        }
        (self.lair.stage, self.lair.time, self.lair.offering) = (Some(Stage::Start), 0, offering);
        self.open_exit(false);
    }

    fn enter_stage(&mut self, stage: Stage) {
        (self.lair.stage, self.lair.time) = (Some(stage), 0);
    }

    fn abort_return(&mut self) {
        (self.lair.stage, self.lair.time) = (None, 0);
        self.lair.offering.clear();
        self.calm_crystals();
        self.open_exit(true);
    }

    /// The crystals on the pillars can be destroyed again.
    fn calm_crystals(&mut self) {
        for pillar in Pillar::all(self.level.seed) {
            for index in self.crystals_in(column(&pillar)) {
                self.set_crystal(index, |shard| (shard.beam, shard.hard) = (None, false));
            }
        }
    }

    fn advance_return(&mut self, offering: &[usize], time: i32) {
        let aim = |server: &mut Self, at: Option<BlockPos>| {
            offering.iter().for_each(|index| server.set_crystal(*index, |shard| shard.beam = at));
        };
        let roar = packets::level_event(3001, NEST, 0);
        match self.lair.stage {
            Some(Stage::Start) => {
                aim(self, Some(NEST));
                self.enter_stage(Stage::Preparing);
            }
            Some(Stage::Preparing) => match time {
                0 | 50 | 51 | 52 | 95..=99 => _ = self.tracker.emit(ChunkPos::of(NEST), &roar),
                100.. => self.enter_stage(Stage::Pillars),
                _ => {}
            },
            Some(Stage::Pillars) => {
                let pillar = Pillar::all(self.level.seed).get((time / RAISE) as usize).copied();
                match (time % RAISE, pillar) {
                    (0, None) => self.enter_stage(Stage::Dragon),
                    (0, Some(pillar)) => aim(self, Some(BlockPos::new(pillar.x, pillar.height + 1, pillar.z))),
                    (39, Some(pillar)) => self.rebuild(pillar),
                    _ => {}
                }
            }
            Some(Stage::Dragon) => match time {
                0 => aim(self, Some(NEST)),
                1..5 | 80..100 => _ = self.tracker.emit(ChunkPos::of(NEST), &roar),
                100.. => {
                    (self.lair.stage, self.lair.time, self.lair.slain) = (None, 0, false);
                    self.lair.offering.clear();
                    self.hatch();
                    self.calm_crystals();
                    for index in offering {
                        let Some(at) = self.entities.get(*index).map(|e| e.pos) else { continue };
                        self.remove_entity(*index);
                        self.blast(at, 6.0, Blame::Nobody, false, false);
                    }
                    self.count_crystals();
                }
                _ => {}
            },
            None => {}
        }
    }

    fn rebuild(&mut self, pillar: Pillar) {
        let top = BlockPos::new(pillar.x, pillar.height, pillar.z);
        for y in -10..=10 {
            for (x, z) in (-10..=10).flat_map(|x| (-10..=10).map(move |z| (x, z))) {
                let pos = top.offset(x, y, z);
                if !self.data.is_air(self.world.block(pos)) {
                    self.world.spill(pos);
                    self.world.place(pos, 0);
                }
            }
        }
        let at = [f64::from(top.x) + 0.5, f64::from(top.y), f64::from(top.z) + 0.5];
        self.blast(at, 5.0, Blame::Nobody, true, false);
        self.world.raise(pillar);
        let shard = Shard { beam: Some(NEST), hard: true, bare: false };
        let yaw = self.rng.f32() * 360.0;
        self.spawn_prop(Prop::Crystal(shard), pillar.top(), yaw);
    }

    /// The egg flees from whoever touches it.
    pub fn startle_egg(&mut self, pos: BlockPos) {
        let state = self.world.block(pos);
        for _ in 0..1000 {
            let mut shift = |reach: u32| self.rng.below(reach) as i32 - self.rng.below(reach) as i32;
            let goal = pos.offset(shift(16), shift(8), shift(16));
            let inside = (self.world.dim.min_y()..=self.world.dim.max_y()).contains(&goal.y);
            if inside
                && self.world.is_loaded(ChunkPos::of(goal))
                && self.data.is_air(self.world.block(goal))
                && !self.data.is_air(self.world.block(goal.offset(0, -1, 0)))
            {
                let value = pack_shift(pos, goal, [16, 8, 16]);
                self.tracker.emit(ChunkPos::of(pos), &packets::level_event(2015, pos, value));
                self.world.place(goal, state);
                self.world.place(pos, 0);
                return;
            }
        }
    }
}

/// The way between two blocks in the form in which clients draw a trail along it
pub fn pack_shift(from: BlockPos, to: BlockPos, reach: [i32; 3]) -> i32 {
    let way = [to.x - from.x, to.y - from.y, to.z - from.z];
    let [x, y, z]: [i32; 3] = std::array::from_fn(|i| (way[i] + reach[i]) & 0xFF);
    x << 16 | y << 8 | z
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fight_survives_a_restart() {
        let lair = Lair {
            scanned: true,
            slain: true,
            before: true,
            stage: Some(Stage::ALL[2].0),
            time: 40,
            dragon: Some(Uuid(7)),
            exit: Some(BlockPos::new(0, 60, 0)),
            gateways: Some(vec![3, 1, 4]),
            offering: vec![Uuid(1), Uuid(2)],
            ..Lair::default()
        };
        let back = Lair::restore(&lair.store());
        assert!(back.scanned && back.slain && back.before);
        assert_eq!((back.stage, back.time, back.dragon, back.exit), (lair.stage, 40, lair.dragon, lair.exit));
        assert_eq!((back.gateways, back.offering), (lair.gateways, lair.offering));
        assert!(!Lair::restore(&Compound::new()).scanned, "a new End is looked at first");
    }

    #[test]
    fn shifts_fit_into_a_number() {
        let from = BlockPos::new(5, 60, -3);
        assert_eq!(pack_shift(from, from, [8; 3]), 0x08_08_08);
        assert_eq!(pack_shift(from, from.offset(1, -8, 8), [8; 3]), 0x09_00_10);
    }
}
