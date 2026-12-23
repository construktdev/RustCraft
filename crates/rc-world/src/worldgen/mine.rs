//! Abandoned mineshafts: a room from which corridors, crossings and stairs branch off.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rc_data::{GameData, state_flags};
use rc_protocol::{BlockPos, Compound, Nbt};
use serde_json::Value;

use super::biome_set;
use super::cells::Bounds;
use super::climate::BiomeSet;
use super::frame::{Frame, ahead, beyond};
use super::proto::RAW_SURFACE;
use super::random::Random;
use super::relic::state;
use super::shape::{ALL, DOWN, EAST, NORTH, SOUTH, UP, WEST, axis, opposite};
use super::stone::spawner;
use super::structure::{Part, Piece, Plan, Site, Works};
use super::values::text;
use super::{MAX_Y, MIN_Y, SEA_LEVEL};

type Result<T> = std::result::Result<T, String>;

const MAX_DEPTH: i32 = 8;
/// Pieces may begin this far from the first room.
const REACH: i32 = 80;
const SECTION: i32 = 5;

struct Timber {
    log: u16,
    planks: u16,
    /// Posts at the western and eastern edge, plus one without a connection
    posts: [u16; 2],
    fence: u16,
    chain: u16,
    cave_air: u16,
    cobweb: u16,
    torches: [u16; 2],
    rail: u16,
    crossways: u16,
    /// No mineshaft may stand here.
    forbidden: BiomeSet,
}

pub struct Mine {
    timber: Arc<Timber>,
    mesa: bool,
}

impl Mine {
    pub fn new(data: &GameData, json: &Value) -> Result<Self> {
        let mesa = text(json, "mineshaft_type")? == "mesa";
        let wood = if mesa { "dark_oak" } else { "oak" };
        let state = |name: &str| state(data, name);
        let timber = Timber {
            log: state(&format!("{wood}_log"))?,
            planks: state(&format!("{wood}_planks"))?,
            posts: [state(&format!("{wood}_fence[west=true]"))?, state(&format!("{wood}_fence[east=true]"))?],
            fence: state(&format!("{wood}_fence"))?,
            chain: state("iron_chain")?,
            cave_air: state("cave_air")?,
            cobweb: state("cobweb")?,
            torches: [state("wall_torch[facing=south]")?, state("wall_torch[facing=north]")?],
            rail: state("rail[shape=north_south]")?,
            crossways: state("rail[shape=east_west]")?,
            forbidden: biome_set(data, &Value::from("#mineshaft_blocking"))?,
        };
        Ok(Self { timber: Arc::new(timber), mesa })
    }
}

enum Shape {
    /// The first room with the passages to its neighbors
    Room(Vec<Bounds>),
    Corridor {
        rails: bool,
        webs: bool,
    },
    Crossing,
    Stairs,
}

struct Shaft {
    bounds: Bounds,
    facing: usize,
    shape: Shape,
}

/// Mineshaft in the making.
struct Dig<'a> {
    random: &'a mut Random,
    shafts: Vec<Shaft>,
}

impl Dig<'_> {
    fn is_free(&self, bounds: &Bounds) -> bool {
        !self.shafts.iter().any(|shaft| shaft.bounds.meets(bounds))
    }

    fn extend(&mut self, foot: BlockPos, facing: usize, depth: i32) -> Option<Bounds> {
        let start = self.shafts[0].bounds.min;
        if depth > MAX_DEPTH || (foot.x - start.x).abs() > REACH || (foot.z - start.z).abs() > REACH {
            return None;
        }
        let shaft = self.choose(foot, facing)?;
        let bounds = shaft.bounds;
        let kind = std::mem::discriminant(&shaft.shape);
        self.shafts.push(shaft);
        let depth = depth + 1;
        if kind == std::mem::discriminant(&Shape::Crossing) {
            self.branch(&bounds, facing, depth);
        } else if kind == std::mem::discriminant(&Shape::Stairs) {
            self.extend(beyond(&bounds, facing, 0, 0), facing, depth);
        } else {
            self.follow(&bounds, facing, depth);
        }
        Some(bounds)
    }

    fn choose(&mut self, foot: BlockPos, facing: usize) -> Option<Shaft> {
        let choice = self.random.below(100);
        let free = |dig: &Self, bounds: Bounds| dig.is_free(&bounds).then_some(bounds);
        let (bounds, shape) = if choice >= 80 {
            let height = if self.random.below(4) == 0 { 7 } else { 3 };
            (free(self, ahead(foot, facing, [-1, 0], [5, height, 5]))?, Shape::Crossing)
        } else if choice >= 70 {
            (free(self, ahead(foot, facing, [0, -5], [3, 8, 9]))?, Shape::Stairs)
        } else {
            let longest = self.random.below(3) + 2;
            let mut sizes = (1..=longest).rev().map(|n| ahead(foot, facing, [0, 0], [3, 3, n * SECTION]));
            let bounds = sizes.find(|bounds| self.is_free(bounds))?;
            let rails = self.random.below(3) == 0;
            (bounds, Shape::Corridor { rails, webs: !rails && self.random.below(23) == 0 })
        };
        Some(Shaft { bounds, facing, shape })
    }

    /// How it continues after a crossing.
    fn branch(&mut self, bounds: &Bounds, facing: usize, depth: i32) {
        for face in [NORTH, SOUTH, WEST, EAST] {
            if face != opposite(facing) {
                self.extend(beyond(bounds, face, 1, 0), face, depth);
            }
        }
        if bounds.size()[1] > 3 {
            for face in [NORTH, WEST, EAST, SOUTH] {
                if self.random.coin() {
                    self.extend(beyond(bounds, face, 1, 4), face, depth);
                }
            }
        }
    }

    /// How it continues at the end and at the sides of a corridor.
    fn follow(&mut self, bounds: &Bounds, facing: usize, depth: i32) {
        let [w, _, d] = bounds.size();
        let (lanes, length) = if axis(facing) == 1 { ([WEST, EAST], d) } else { ([NORTH, SOUTH], w) };
        let end = self.random.below(4);
        let up = self.random.below(3) - 1;
        let (face, along) = match end {
            0 | 1 => (facing, 0),
            side => (lanes[side as usize - 2], if matches!(facing, NORTH | WEST) { 0 } else { length - 4 }),
        };
        self.extend(beyond(bounds, face, along, up), face, depth);
        if depth < MAX_DEPTH {
            for along in (3..=length - 4).step_by(SECTION as usize) {
                if let Some(face) = lanes.get(self.random.below(5) as usize) {
                    self.extend(beyond(bounds, *face, along, 0), *face, depth + 1);
                }
            }
        }
    }

    fn open_room(&mut self) {
        let room = self.shafts[0].bounds;
        let [w, h, d] = room.size();
        let space = (h - 4).max(1);
        let mut doors = Vec::new();
        for (face, width) in [(NORTH, w), (SOUTH, w), (WEST, d), (EAST, d)] {
            let mut along = 0;
            while along < width {
                along += self.random.below(width);
                if along + 3 > width {
                    break;
                }
                let up = self.random.below(space) + 1;
                if let Some(Bounds { mut min, mut max }) = self.extend(beyond(&room, face, along, up), face, 0) {
                    match face {
                        NORTH => (min.z, max.z) = (room.min.z, room.min.z + 1),
                        SOUTH => (min.z, max.z) = (room.max.z - 1, room.max.z),
                        WEST => (min.x, max.x) = (room.min.x, room.min.x + 1),
                        _ => (min.x, max.x) = (room.max.x - 1, room.max.x),
                    }
                    doors.push(Bounds { min, max });
                }
                along += 4;
            }
        }
        self.shafts[0].shape = Shape::Room(doors);
    }
}

impl Plan for Mine {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        site.random.f64();
        let corner = site.corner(50).offset(2, 0, 2);
        let random = &mut site.random;
        let max = corner.offset(7 + random.below(6), 4 + random.below(6), 7 + random.below(6));
        let room = Shaft { bounds: Bounds { min: corner, max }, facing: NORTH, shape: Shape::Room(Vec::new()) };
        let mut dig = Dig { random, shafts: vec![room] };
        dig.open_room();
        let shafts = dig.shafts;
        let whole = shafts.iter().fold(shafts[0].bounds, |all, shaft| all.joined(&shaft.bounds));
        let up = if self.mesa {
            let center = whole.center();
            let surface = site.world.floor(RAW_SURFACE, center.x, center.z);
            let level = if surface <= SEA_LEVEL { SEA_LEVEL } else { site.random.between(SEA_LEVEL, surface) };
            level - center.y
        } else {
            sink(&whole, &mut site.random)
        };
        if !site.suits(site.corner(50 + up).offset(8, 0, 0)) {
            return Vec::new();
        }
        let moved = |bounds: Bounds| bounds.at_height(bounds.min.y + up);
        let pieces = shafts.into_iter().map(|Shaft { bounds, facing, shape }| {
            let shape = match shape {
                Shape::Room(doors) => Shape::Room(doors.into_iter().map(moved).collect()),
                other => other,
            };
            let timber = self.timber.clone();
            Piece::new(moved(bounds), ShaftPart { timber, facing, shape, inhabited: AtomicBool::new(false) })
        });
        pieces.collect()
    }
}

/// Shift with which a structure disappears entirely below sea level.
pub fn sink(whole: &Bounds, random: &mut Random) -> i32 {
    let highest = SEA_LEVEL - 10;
    let mut top = whole.size()[1] + MIN_Y + 1;
    if top < highest {
        top += random.below(highest - top);
    }
    top - whole.max.y
}

struct ShaftPart {
    timber: Arc<Timber>,
    facing: usize,
    shape: Shape,
    /// The spawner of the cave spiders is already in place.
    inhabited: AtomicBool,
}

impl Part for ShaftPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        if self.is_flooded(works) {
            return;
        }
        let bounds = works.bounds;
        let tables = works.region.tables;
        let own = [self.timber.log, self.timber.planks, self.timber.fence, self.timber.chain];
        let spares = |state: u16| own.iter().any(|own| tables.is(state, *own));
        let facing = matches!(self.shape, Shape::Corridor { .. } | Shape::Stairs).then_some(self.facing);
        let mut frame = Frame::new(works, bounds, facing);
        frame.spares = Some(&spares);
        let air = self.timber.cave_air;
        match &self.shape {
            Shape::Room(doors) => {
                let Bounds { min, max } = bounds;
                frame.fill([min.x, min.y + 1, min.z, max.x, max.y.min(min.y + 3), max.z], air);
                for Bounds { min, max } in doors {
                    frame.fill([min.x, max.y - 2, min.z, max.x, max.y, max.z], air);
                }
                self.dome(&mut frame);
            }
            Shape::Crossing => self.crossing(&mut frame),
            Shape::Stairs => {
                frame.fill([0, 5, 0, 2, 7, 1], air);
                frame.fill([0, 0, 7, 2, 2, 8], air);
                for i in 0..5 {
                    frame.fill([0, 5 - i - i32::from(i < 4), 2 + i, 2, 7 - i, 2 + i], air);
                }
            }
            Shape::Corridor { rails, webs } => self.corridor(&mut frame, random, *rails, *webs),
        }
    }
}

impl ShaftPart {
    /// Pieces with water or lava at their edge are not created in the first place.
    fn is_flooded(&self, works: &Works<'_, '_>) -> bool {
        let (near, clip) = (works.bounds.grown(1), works.clip);
        let min = [near.min.x.max(clip.min.x), near.min.y.max(clip.min.y), near.min.z.max(clip.min.z)];
        let max = [near.max.x.min(clip.max.x), near.max.y.min(clip.max.y), near.max.z.min(clip.max.z)];
        let center = BlockPos::new((min[0] + max[0]) / 2, (min[1] + max[1]) / 2, (min[2] + max[2]) / 2);
        let region = &*works.region;
        if self.timber.forbidden.contains(region.biome(center)) {
            return true;
        }
        (0..3).any(|across| {
            let [u, v] = [(across + 1) % 3, (across + 2) % 3];
            [min[across], max[across]].into_iter().any(|at| {
                (min[u]..=max[u]).any(|a| {
                    (min[v]..=max[v]).any(|b| {
                        let mut p = [0; 3];
                        (p[across], p[u], p[v]) = (at, a, b);
                        region.tables.is_liquid(region.get(BlockPos::new(p[0], p[1], p[2])))
                    })
                })
            })
        })
    }

    fn dome(&self, frame: &mut Frame<'_, '_, '_>) {
        let Bounds { min, max } = frame.bounds;
        let floor = min.y + 4;
        let size = |min: i32, max: i32| (max - min + 1) as f32;
        let (w, h, d) = (size(min.x, max.x), size(floor, max.y), size(min.z, max.z));
        let (cx, cz) = (min.x as f32 + w / 2.0, min.z as f32 + d / 2.0);
        frame.each([min.x, floor, min.z, max.x, max.y, max.z], |_, [x, y, z], _| {
            let dx = (x as f32 - cx) / (w * 0.5);
            let dy = (y - floor) as f32 / h;
            let dz = (z as f32 - cz) / (d * 0.5);
            (dx * dx + dy * dy + dz * dz <= 1.05).then_some(self.timber.cave_air)
        });
    }

    fn lay_plank(&self, frame: &mut Frame<'_, '_, '_>, x: i32, y: i32, z: i32) {
        if frame.is_buried(x, y, z) {
            let p = frame.at(x, y, z);
            if !frame.works.region.is_sturdy(p, UP) {
                frame.works.region.set(p, self.timber.planks);
            }
        }
    }

    fn crossing(&self, frame: &mut Frame<'_, '_, '_>) {
        let Bounds { min, max } = frame.bounds;
        let air = self.timber.cave_air;
        let cross = |frame: &mut Frame<'_, '_, '_>, y0: i32, y1: i32| {
            frame.fill([min.x + 1, y0, min.z, max.x - 1, y1, max.z], air);
            frame.fill([min.x, y0, min.z + 1, max.x, y1, max.z - 1], air);
        };
        if max.y - min.y >= 3 {
            cross(frame, min.y, min.y + 2);
            cross(frame, max.y - 2, max.y);
            frame.fill([min.x + 1, min.y + 3, min.z + 1, max.x - 1, min.y + 3, max.z - 1], air);
        } else {
            cross(frame, min.y, max.y);
        }
        for (x, z) in [min.x + 1, max.x - 1].into_iter().flat_map(|x| [(x, min.z + 1), (x, max.z - 1)]) {
            if !frame.is_air(x, max.y + 1, z) {
                frame.fill([x, min.y, z, x, max.y, z], self.timber.planks);
            }
        }
        for (x, z) in (min.x..=max.x).flat_map(|x| (min.z..=max.z).map(move |z| (x, z))) {
            self.lay_plank(frame, x, min.y - 1, z);
        }
    }

    fn corridor(&self, frame: &mut Frame<'_, '_, '_>, random: &mut Random, rails: bool, webs: bool) {
        let timber = &*self.timber;
        let [w, _, d] = frame.bounds.size();
        let sections = w.max(d) / SECTION;
        let end = sections * SECTION - 1;
        frame.fill([0, 0, 0, 2, 1, end], timber.cave_air);
        frame.sprinkle(random, 0.8, [0, 2, 0, 2, 2, end], timber.cave_air, false);
        if webs {
            frame.sprinkle(random, 0.6, [0, 0, 0, 2, 1, end], timber.cobweb, true);
        }
        for z in (0..sections).map(|section| 2 + section * SECTION) {
            self.support(frame, random, z);
            for (chance, away) in [(0.1, -1), (0.1, 1), (0.05, -2), (0.05, 2)] {
                self.web(frame, random, chance, 0, z + away);
                self.web(frame, random, chance, 2, z + away);
            }
            for (x, away) in [(2, -1), (0, 1)] {
                if random.below(100) == 0 {
                    self.cart(frame, random, x, z + away);
                }
            }
            if webs && !self.inhabited.load(Ordering::Relaxed) {
                let z = z - 1 + random.below(3);
                if frame.inside(frame.at(1, 0, z)) && frame.is_buried(1, 0, z) {
                    self.inhabited.store(true, Ordering::Relaxed);
                    let p = frame.at(1, 0, z);
                    let region = &mut *frame.works.region;
                    region.set(p, region.tables.blocks.spawner);
                    region.furnish(p, spawner("cave_spider"));
                }
            }
        }
        for (x, z) in (0..=2).flat_map(|x| (0..=end).map(move |z| (x, z))) {
            self.lay_plank(frame, x, -1, z);
        }
        let ends = [2, end - 2];
        for z in &ends[..if sections > 1 { 2 } else { 1 }] {
            for x in [0, 2] {
                if frame.works.region.tables.is(frame.get(x, -1, *z), timber.planks) {
                    self.brace(frame.works, frame.at(x, -1, *z));
                }
            }
        }
        if rails {
            for z in 0..=end {
                let floor = frame.get(1, -1, z);
                let data = frame.works.region.tables.data;
                if !data.is_air(floor) && data.has(floor, state_flags::FULL_OPAQUE) {
                    let chance = if frame.is_buried(1, 0, z) { 0.7 } else { 0.9 };
                    frame.maybe(random, chance, timber.rail, 1, 0, z);
                }
            }
        }
    }

    fn support(&self, frame: &mut Frame<'_, '_, '_>, random: &mut Random, z: i32) {
        if (0..=2).any(|x| frame.is_air(x, 3, z)) {
            return;
        }
        let timber = &*self.timber;
        frame.fill([0, 0, z, 0, 1, z], timber.posts[0]);
        frame.fill([2, 0, z, 2, 1, z], timber.posts[1]);
        if random.below(4) == 0 {
            frame.set(timber.planks, 0, 2, z);
            frame.set(timber.planks, 2, 2, z);
        } else {
            frame.fill([0, 2, z, 2, 2, z], timber.planks);
            frame.maybe(random, 0.05, timber.torches[0], 1, 2, z - 1);
            frame.maybe(random, 0.05, timber.torches[1], 1, 2, z + 1);
        }
    }

    fn web(&self, frame: &mut Frame<'_, '_, '_>, random: &mut Random, chance: f32, x: i32, z: i32) {
        if frame.is_buried(x, 2, z) && random.f32() < chance {
            let p = frame.at(x, 2, z);
            let holds = |face: &usize| {
                let near = p.step(*face);
                frame.inside(near) && frame.works.region.is_sturdy(near, opposite(*face))
            };
            if ALL.iter().filter(|face| holds(face)).count() >= 2 {
                frame.set(self.timber.cobweb, x, 2, z);
            }
        }
    }

    /// Minecart with a chest.
    fn cart(&self, frame: &mut Frame<'_, '_, '_>, random: &mut Random, x: i32, z: i32) {
        let p = frame.at(x, 0, z);
        if frame.inside(p) && frame.works.region.is_air(p) && !frame.works.region.is_air(p.step(DOWN)) {
            let rail = if random.coin() { self.timber.rail } else { self.timber.crossways };
            frame.set(rail, x, 0, z);
            let cart = Compound::new()
                .with("id", Nbt::String("minecraft:chest_minecart".to_owned()))
                .with("LootTable", Nbt::String("minecraft:chests/abandoned_mineshaft".to_owned()))
                .with("LootTableSeed", Nbt::Long(random.long()));
            let center = [p.x, p.y, p.z].map(|at| f64::from(at) + 0.5);
            frame.works.region.invite(cart, center);
        }
    }

    /// Supports a walkway in the air: a pillar downwards or a chain to the ceiling.
    fn brace(&self, works: &mut Works<'_, '_>, p: BlockPos) {
        const DEEPEST: i32 = 20;
        const HIGHEST: i32 = 50;
        if !works.clip.contains(p) {
            return;
        }
        let region = &mut *works.region;
        let tables = region.tables;
        let yields = |state: u16| {
            tables.data.is_air(state) || tables.is_liquid(state) || tables.overbuilt.contains(tables.block(state))
        };
        let falls = |state: u16| {
            matches!(
                &*tables.data.block(state).kind,
                "SandBlock" | "ColoredFallingBlock" | "ConcretePowderBlock" | "AnvilBlock" | "DragonEggBlock"
            )
        };
        let (mut down, mut up, mut far) = (true, true, 1);
        while down || up {
            if down {
                let below = p.offset(0, -far, 0);
                let state = region.get(below);
                let open = yields(state) && !tables.is(state, tables.blocks.lava);
                if !open && region.is_sturdy(below, UP) {
                    for y in 1 - far..=-1 {
                        region.set(p.offset(0, y, 0), self.timber.log);
                    }
                    return;
                }
                down = far <= DEEPEST && open && below.y > MIN_Y + 1;
            }
            if up {
                let above = p.offset(0, far, 0);
                let state = region.get(above);
                let open = yields(state);
                if !open && tables.data.supports_center(state, DOWN) && !falls(state) {
                    region.set(p.step(UP), self.timber.fence);
                    for y in 2..far {
                        region.set(p.offset(0, y, 0), self.timber.chain);
                    }
                    return;
                }
                up = far <= HIGHEST && open && above.y < MAX_Y - 1;
            }
            far += 1;
        }
    }
}
