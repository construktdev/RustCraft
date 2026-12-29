//! Features in the rock: ores, lakes, geodes, dungeons, fossils and springs.

use std::f32::consts::PI;
use std::sync::Arc;

use rc_data::{BlockSet, state_flags};
use rc_protocol::{BlockPos, Compound, Nbt};
use serde_json::{Value, json};

use super::carver::sin;
use super::cells::{Bounds, block_box};
use super::feature::{Feature, Library};
use super::noise::Layers;
use super::predicate::{Provider, Test, block_set};
use super::proto::RAW_FLOOR;
use super::random::Random;
use super::region::Region;
use super::shape::{ALL, DOWN, EAST, FACES, HORIZONTAL, NORTH, SOUTH, UP, WEST, clockwise, face_of, opposite};
use super::template::{Match, Processor, Settings, Template, Turn};
use super::values::{Ints, field, float, int, int_or, list};
use super::{MAX_Y, MIN_Y, block_state};

type Result<T> = std::result::Result<T, String>;

pub struct Ore {
    /// Replaceable blocks and what they become
    targets: Vec<(Match, u16)>,
    size: usize,
    /// How often a block exposed to air is dropped
    discard: f32,
}

impl Ore {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let data = library.data;
        let targets = list(json, "targets")?.iter().map(|entry| {
            Ok((Match::parse(data, field(entry, "target")?)?, block_state(data, field(entry, "state")?)?))
        });
        Ok(Self {
            targets: targets.collect::<Result<_>>()?,
            size: int(json, "size")? as usize,
            discard: float(json, "discard_chance_on_air_exposure")?,
        })
    }

    /// Spheres along the vein, without those lying entirely inside another.
    fn blobs(&self, random: &mut Random, from: [f64; 3], to: [f64; 3]) -> Vec<([f64; 3], f64)> {
        let size = self.size as f32;
        let mut blobs: Vec<([f64; 3], f64)> = (0..self.size)
            .map(|i| {
                let step = i as f32 / size;
                let along = f64::from(step);
                let center = std::array::from_fn(|axis| from[axis] + along * (to[axis] - from[axis]));
                let width = random.f64() * f64::from(size) / 16.0;
                (center, (f64::from(sin(f64::from(PI * step)) + 1.0) * width + 1.0) / 2.0)
            })
            .collect();
        for a in 0..blobs.len() {
            for b in a + 1..blobs.len() {
                if blobs[a].1 <= 0.0 {
                    break;
                }
                if blobs[b].1 <= 0.0 {
                    continue;
                }
                let gap: [f64; 3] = std::array::from_fn(|axis| blobs[a].0[axis] - blobs[b].0[axis]);
                let excess = blobs[a].1 - blobs[b].1;
                if excess * excess > gap[0] * gap[0] + gap[1] * gap[1] + gap[2] * gap[2] {
                    blobs[if excess > 0.0 { b } else { a }].1 = -1.0;
                }
            }
        }
        blobs
    }

    fn replace(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let state = region.get(p);
        for (from, to) in &self.targets {
            if !from.fits(region.tables, random, state, p) {
                continue;
            }
            let anywhere = self.discard <= 0.0 || self.discard < 1.0 && random.f32() >= self.discard;
            if anywhere || !ALL.iter().any(|face| region.is_air(p.step(*face))) {
                return region.set_quietly(p, *to);
            }
        }
        false
    }
}

impl Feature for Ore {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let size = self.size as f32;
        let angle = f64::from(random.f32() * PI);
        let spread = size / 8.0;
        let reach = ((size / 16.0 * 2.0 + 1.0) / 2.0).ceil() as i32;
        let (dx, dz) = (angle.sin() * f64::from(spread), angle.cos() * f64::from(spread));
        let [x, z] = [p.x, p.z].map(f64::from);
        let [y0, y1] = [0; 2].map(|_: i32| f64::from(p.y + random.below(3) - 2));

        let margin = spread.ceil() as i32 + reach;
        let start = [p.x - margin, p.y - 2 - reach, p.z - margin];
        let (width, height) = (2 * margin, 2 * (2 + reach));
        let mut columns = (0..=width).flat_map(|dx| (0..=width).map(move |dz| (start[0] + dx, start[2] + dz)));
        if !columns.any(|(x, z)| start[1] <= region.height(RAW_FLOOR, x, z)) {
            return false;
        }

        let blobs = self.blobs(random, [x + dx, y0, z + dz], [x - dx, y1, z - dz]);
        let mut seen = vec![0u64; (width * height * (width + 1) + width * (height + 1)) as usize / 64 + 1];
        let mut placed = false;
        for (center, radius) in blobs.into_iter().filter(|b| b.1 >= 0.0) {
            let low: [i32; 3] = std::array::from_fn(|i| ((center[i] - radius).floor() as i32).max(start[i]));
            let high: [i32; 3] = std::array::from_fn(|i| ((center[i] + radius).floor() as i32).max(low[i]));
            let square = |v: i32, axis: usize| ((f64::from(v) + 0.5 - center[axis]) / radius).powi(2);
            for x in low[0]..=high[0] {
                let dx = square(x, 0);
                if dx >= 1.0 {
                    continue;
                }
                for y in low[1]..=high[1] {
                    let dy = dx + square(y, 1);
                    if dy >= 1.0 {
                        continue;
                    }
                    for z in low[2]..=high[2] {
                        if dy + square(z, 2) >= 1.0 || !region.dim().holds(y) {
                            continue;
                        }
                        let cell = (x - start[0]) + (y - start[1]) * width + (z - start[2]) * width * height;
                        let (word, bit) = (cell as usize / 64, 1 << (cell as usize % 64));
                        if seen[word] & bit == 0 {
                            seen[word] |= bit;
                            let p = BlockPos::new(x, y, z);
                            if region.reaches(p) {
                                placed |= self.replace(region, random, p);
                            }
                        }
                    }
                }
            }
        }
        placed
    }
}

/// Single blocks of an ore, strewn around the origin.
pub struct Scattered(Ore);

impl Scattered {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ore::parse(library, json).map(Self)
    }
}

impl Feature for Scattered {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        const FARTHEST: i32 = 7;
        for i in 0..random.below(self.0.size as i32 + 1) {
            let mut shift = || {
                let first = random.f32();
                ((first - random.f32()) * i.min(FARTHEST) as f32 + 0.5).floor() as i32
            };
            let (x, y, z) = (shift(), shift(), shift());
            self.0.replace(region, random, p.offset(x, y, z));
        }
        true
    }
}

/// Flat disks of sand, gravel or clay.
pub struct Disk {
    states: Provider,
    target: Test,
    radius: Ints,
    half_height: i32,
}

impl Disk {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            states: library.provider(json, "state_provider")?,
            target: Test::parse(library.data, field(json, "target")?)?,
            radius: Ints::parse(field(json, "radius")?)?,
            half_height: int(json, "half_height")?,
        })
    }
}

impl Feature for Disk {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let radius = self.radius.get(random);
        let mut any = false;
        for column in block_box(p.offset(-radius, 0, -radius), p.offset(radius, 0, radius)) {
            if (column.x - p.x).pow(2) + (column.z - p.z).pow(2) > radius * radius {
                continue;
            }
            let mut above = false;
            for dy in (-self.half_height..=self.half_height).rev() {
                let p = column.offset(0, dy, 0);
                if !self.target.holds(region, p) {
                    above = false;
                } else if let Some(state) = self.states.choice(region, random, p) {
                    region.set(p, state);
                    if !above {
                        region.mark_above(p);
                    }
                    (above, any) = (true, true);
                }
            }
        }
        any
    }
}

/// Underground or open lakes.
pub struct Lake {
    fluid: Provider,
    barrier: Provider,
    allowed: Test,
    hollow: Test,
    shore: Test,
}

impl Lake {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let test = |key: &str| Test::parse(library.data, field(json, key)?);
        Ok(Self {
            fluid: library.provider(json, "fluid")?,
            barrier: library.provider(json, "barrier")?,
            allowed: test("can_place_feature")?,
            hollow: test("can_replace_with_air_or_fluid")?,
            shore: test("can_replace_with_barrier")?,
        })
    }
}

/// 16 x 8 x 16 cells, y runs fastest, then z.
struct Basin(Vec<bool>);

impl Basin {
    fn new(random: &mut Random) -> Self {
        let mut basin = Self(vec![false; 2048]);
        for _ in 0..random.below(4) + 4 {
            let xr = random.f64() * 6.0 + 3.0;
            let yr = random.f64() * 4.0 + 2.0;
            let zr = random.f64() * 6.0 + 3.0;
            let xp = random.f64() * (16.0 - xr - 2.0) + 1.0 + xr / 2.0;
            let yp = random.f64() * (8.0 - yr - 4.0) + 2.0 + yr / 2.0;
            let zp = random.f64() * (16.0 - zr - 2.0) + 1.0 + zr / 2.0;
            let square = |v: i32, center: f64, radius: f64| ((f64::from(v) - center) / (radius / 2.0)).powi(2);
            for (x, y, z) in Self::cells() {
                let inner = (1..15).contains(&x) && (1..15).contains(&z) && (1..7).contains(&y);
                if inner && square(x, xp, xr) + square(y, yp, yr) + square(z, zp, zr) < 1.0 {
                    basin.0[Self::index(x, y, z)] = true;
                }
            }
        }
        basin
    }

    const fn index(x: i32, y: i32, z: i32) -> usize {
        ((x * 16 + z) * 8 + y) as usize
    }

    fn cells() -> impl Iterator<Item = (i32, i32, i32)> {
        (0..2048).map(|i| (i >> 7, i & 7, i >> 3 & 15))
    }

    fn get(&self, x: i32, y: i32, z: i32) -> bool {
        (0..16).contains(&x) && (0..8).contains(&y) && (0..16).contains(&z) && self.0[Self::index(x, y, z)]
    }

    /// Dry cells that border the lake.
    fn shore(&self) -> impl Iterator<Item = (i32, i32, i32)> {
        Self::cells().filter(|(x, y, z)| {
            let near = [(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, 1, 0), (0, -1, 0)];
            !self.get(*x, *y, *z) && near.iter().any(|(dx, dy, dz)| self.get(x + dx, y + dy, z + dz))
        })
    }
}

impl Feature for Lake {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        if p.y <= MIN_Y + 4 {
            return false;
        }
        let (data, blocks) = (region.tables.data, region.tables.blocks);
        let p = p.offset(-8, -4, -8);
        let basin = Basin::new(random);
        let fluid = self.fluid.state(region, random, p);
        for (x, y, z) in basin.shore() {
            let p = p.offset(x, y, z);
            let state = region.get(p);
            let tight = if y >= 4 {
                !region.tables.is_liquid(state)
            } else {
                data.has(state, state_flags::SOLID) || state == fluid
            };
            if !tight || !self.allowed.holds(region, p) {
                return false;
            }
        }
        for (x, y, z) in Basin::cells().filter(|(x, y, z)| basin.get(*x, *y, *z)) {
            let p = p.offset(x, y, z);
            if self.hollow.holds(region, p) {
                region.set(p, if y >= 4 { blocks.cave_air } else { fluid });
                if y >= 4 {
                    region.mark_above(p);
                }
            }
        }
        let barrier = self.barrier.state(region, random, p);
        if !data.is_air(barrier) {
            for (x, y, z) in basin.shore() {
                let p = p.offset(x, y, z);
                if (y < 4 || random.below(2) != 0) && region.has(p, state_flags::SOLID) && self.shore.holds(region, p) {
                    region.set(p, barrier);
                    region.mark_above(p);
                }
            }
        }
        if data.fluid[usize::from(fluid)] == 1 {
            for (x, z) in (0..256).map(|i| (i >> 4, i & 15)) {
                let p = p.offset(x, 4, z);
                if region.freezes(region.biome(p), p) && self.hollow.holds(region, p) {
                    region.set(p, blocks.ice);
                }
            }
        }
        true
    }
}

/// Hollow spheres full of amethyst.
pub struct Geode {
    /// Air, crystal, crystal with buds, calcite, basalt
    filling: Provider,
    inner: Provider,
    alternate: Provider,
    middle: Provider,
    outer: Provider,
    buds: Vec<u16>,
    keep: BlockSet,
    invalid: BlockSet,
    layers: [f64; 4],
    crack: [f64; 2],
    crack_offset: i32,
    bud_chance: f64,
    alternate_chance: f64,
    buds_need_alternate: bool,
    wall: Ints,
    points: Ints,
    offset: Ints,
    reach: [i32; 2],
    noise: Layers,
    roughness: f64,
    max_invalid: i32,
}

impl Geode {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let blocks = field(json, "blocks")?;
        let (layers, crack) = (&json["layers"], &json["crack"]);
        let double = |json: &Value, key: &str, default: f64| json[key].as_f64().unwrap_or(default);
        let ints = |key: &str, min: i32, max: i32| json.get(key).map_or(Ok(Ints::Uniform(min, max)), Ints::parse);
        let provider = |key: &str| library.provider(blocks, key);
        let shape = json!({"base_octave": -4, "normalize": "legacy"});
        Ok(Self {
            filling: provider("filling_provider")?,
            inner: provider("inner_layer_provider")?,
            alternate: provider("alternate_inner_layer_provider")?,
            middle: provider("middle_layer_provider")?,
            outer: provider("outer_layer_provider")?,
            buds: list(blocks, "inner_placements")?
                .iter()
                .map(|state| block_state(library.data, state))
                .collect::<Result<_>>()?,
            keep: block_set(library.data, field(blocks, "cannot_replace")?)?,
            invalid: block_set(library.data, field(blocks, "invalid_blocks")?)?,
            layers: [("filling", 1.7), ("inner_layer", 2.2), ("middle_layer", 3.2), ("outer_layer", 4.2)]
                .map(|(key, default)| double(layers, key, default)),
            crack: [double(crack, "generate_crack_chance", 1.0), double(crack, "base_crack_size", 2.0)],
            crack_offset: int_or(crack, "crack_point_offset", 2),
            bud_chance: double(json, "use_potential_placements_chance", 0.35),
            alternate_chance: double(json, "use_alternate_layer0_chance", 0.0),
            buds_need_alternate: json["placements_require_layer0_alternate"].as_bool().unwrap_or(true),
            wall: ints("outer_wall_distance", 4, 5)?,
            points: ints("distribution_points", 3, 4)?,
            offset: ints("point_offset", 1, 2)?,
            reach: [int_or(json, "min_gen_offset", -16), int_or(json, "max_gen_offset", 16)],
            noise: Layers::parse(&shape, &mut Random::linear(library.seed))?,
            roughness: double(json, "noise_multiplier", 0.05),
            max_invalid: int(json, "invalid_blocks_threshold")?,
        })
    }

    fn set(&self, region: &mut Region<'_>, p: BlockPos, state: u16) {
        if !self.keep.contains(region.tables.block(region.get(p))) {
            region.set(p, state);
        }
    }

    fn cover(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos, layer: &Provider) {
        let state = layer.state(region, random, p);
        self.set(region, p, state);
    }
}

fn distance_squared(a: BlockPos, b: BlockPos) -> f64 {
    let [dx, dy, dz] = [a.x - b.x, a.y - b.y, a.z - b.z].map(f64::from);
    dx * dx + dy * dy + dz * dz
}

impl Feature for Geode {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let (data, blocks) = (region.tables.data, region.tables.blocks);
        let count = self.points.get(random);
        let excess = f64::from(count) / f64::from(self.wall.max());
        let level = |depth: f64| 1.0 / depth.sqrt();
        let [filling, inner, middle, outer] = self.layers;
        let (filling, inner) = (level(filling), level(inner + excess));
        let (middle, outer) = (level(middle + excess), level(outer + excess));
        let crack_size = level(self.crack[1] + random.f64() / 2.0 + if count > 3 { excess } else { 0.0 });
        let cracked = f64::from(random.f32()) < self.crack[0];

        let mut points = Vec::new();
        let mut invalid = 0;
        for _ in 0..count {
            let [x, y, z] = [0; 3].map(|_: i32| self.wall.get(random));
            let point = p.offset(x, y, z);
            let state = region.get(point);
            if data.is_air(state) || self.invalid.contains(region.tables.block(state)) {
                invalid += 1;
                if invalid > self.max_invalid {
                    return false;
                }
            }
            points.push((point, f64::from(self.offset.get(random))));
        }
        let mut cracks = Vec::new();
        if cracked {
            let far = count * 2 + 1;
            let (x, z) = [(far, 0), (0, far), (far, far), (0, 0)][random.below(4) as usize];
            cracks.extend([7, 5, 1].map(|y| p.offset(x, y, z)));
        }

        let mut buds = Vec::new();
        let [low, high] = self.reach.map(|r| p.offset(r, r, r));
        for p in block_box(low, high) {
            let noise = f64::from(self.noise.at(f64::from(p.x), f64::from(p.y), f64::from(p.z))) * self.roughness;
            let shell =
                points.iter().fold(0.0, |sum, (point, by)| sum + (level(distance_squared(p, *point) + by) + noise));
            if shell < outer {
                continue;
            }
            if shell >= filling {
                self.cover(region, random, p, &self.filling);
                continue;
            }
            let by = f64::from(self.crack_offset);
            let split = cracks.iter().fold(0.0, |sum, point| sum + (level(distance_squared(p, *point) + by) + noise));
            if cracked && split >= crack_size {
                self.set(region, p, blocks.air);
                for face in ALL {
                    let near = p.step(face);
                    if data.fluid[usize::from(region.get(near))] != 0 {
                        region.flow(near);
                    }
                }
            } else if shell >= inner {
                let alternate = f64::from(random.f32()) < self.alternate_chance;
                self.cover(region, random, p, if alternate { &self.alternate } else { &self.inner });
                if (!self.buds_need_alternate || alternate) && f64::from(random.f32()) < self.bud_chance {
                    buds.push(p);
                }
            } else {
                self.cover(region, random, p, if shell >= middle { &self.middle } else { &self.outer });
            }
        }
        for p in buds {
            let bud = *random.pick(&self.buds);
            for face in ALL {
                let near = p.step(face);
                let there = region.get(near);
                let source = data.has(there, state_flags::FLUID_SOURCE);
                let wet = region.tables.is(there, blocks.water) && data.fluid_level[usize::from(there)] == 8;
                if data.is_air(there) || wet {
                    let bud = data.with(bud, "facing", FACES[face]);
                    self.set(region, near, data.with(bud, "waterlogged", if source { "true" } else { "false" }));
                    break;
                }
            }
        }
        true
    }
}

/// Turns a chest away from the wall.
pub fn turn_chest(region: &Region<'_>, p: BlockPos, chest: u16) -> u16 {
    let data = region.tables.data;
    let wall = |face: usize| region.has(p.step(face), state_flags::FULL_OPAQUE);
    let mut walls = HORIZONTAL.into_iter().filter(|face| wall(*face));
    // A chest next to it leaves the orientation as it is, as long as there is at most one wall in
    // front of it.
    let mut seen = 0;
    for face in HORIZONTAL {
        if region.tables.is(region.get(p.step(face)), region.tables.blocks.chest) {
            return chest;
        }
        seen += i32::from(wall(face));
        if seen > 1 {
            break;
        }
    }
    let facing = match (walls.next(), walls.next()) {
        (Some(only), None) => opposite(only),
        _ => {
            let first = data.prop(chest, "facing").and_then(face_of).unwrap_or(NORTH);
            let turned = clockwise(opposite(first));
            let options = [first, opposite(first), turned, opposite(turned)];
            options.into_iter().find(|face| !wall(*face)).unwrap_or(opposite(turned))
        }
    };
    data.with(chest, "facing", FACES[facing])
}

/// Content of a chest that is only rolled on completion.
pub fn sealed(id: &str, table: &str, seed: i64) -> Compound {
    Compound::new()
        .with("id", Nbt::String(format!("minecraft:{id}")))
        .with("LootTable", Nbt::String(format!("minecraft:{table}")))
        .with("LootTableSeed", Nbt::Long(seed))
}

pub struct Dungeon {
    keep: BlockSet,
}

impl Dungeon {
    pub fn parse(library: &mut Library<'_>, _: &Value) -> Result<Self> {
        Ok(Self { keep: library.data.block_set("features_cannot_replace") })
    }

    fn set(&self, region: &mut Region<'_>, p: BlockPos, state: u16) {
        if !self.keep.contains(region.tables.block(region.get(p))) {
            region.set(p, state);
        }
    }
}

impl Feature for Dungeon {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let blocks = region.tables.blocks;
        let xr = random.below(2) + 2;
        let zr = random.below(2) + 2;
        let is_wall = |dx: i32, dz: i32| dx.abs() == xr + 1 || dz.abs() == zr + 1;
        let solid = |region: &Region<'_>, p| region.has(p, state_flags::SOLID);
        let mut holes = 0;
        for dx in -xr - 1..=xr + 1 {
            for dy in -1..=4 {
                for dz in -zr - 1..=zr + 1 {
                    let p = p.offset(dx, dy, dz);
                    if (dy == -1 || dy == 4) && !solid(region, p) {
                        return false;
                    }
                    if is_wall(dx, dz) && dy == 0 && region.is_air(p) && region.is_air(p.step(UP)) {
                        holes += 1;
                    }
                }
            }
        }
        if !(1..=5).contains(&holes) {
            return false;
        }
        for dx in -xr - 1..=xr + 1 {
            for dy in (-1..=3).rev() {
                for dz in -zr - 1..=zr + 1 {
                    let p = p.offset(dx, dy, dz);
                    let state = region.get(p);
                    let chest = region.tables.is(state, blocks.chest);
                    if is_wall(dx, dz) || dy == -1 {
                        if p.y >= MIN_Y && !solid(region, p.step(DOWN)) {
                            region.set(p, blocks.cave_air);
                        } else if solid(region, p) && !chest {
                            let mossy = dy == -1 && random.below(4) != 0;
                            self.set(region, p, if mossy { blocks.mossy_cobblestone } else { blocks.cobblestone });
                        }
                    } else if !chest && !region.tables.is(state, blocks.spawner) {
                        self.set(region, p, blocks.cave_air);
                    }
                }
            }
        }
        for _ in 0..2 {
            for _ in 0..3 {
                let x = p.x + random.below(xr * 2 + 1) - xr;
                let p = BlockPos::new(x, p.y, p.z + random.below(zr * 2 + 1) - zr);
                let walls =
                    |region: &Region<'_>| HORIZONTAL.iter().filter(|face| solid(region, p.step(**face))).count();
                if region.is_air(p) && walls(region) == 1 {
                    self.set(region, p, turn_chest(region, p, blocks.chest));
                    if region.tables.is(region.get(p), blocks.chest) {
                        region.furnish(p, sealed("chest", "chests/simple_dungeon", random.long()));
                    }
                    break;
                }
            }
        }
        self.set(region, p, blocks.spawner);
        if region.tables.is(region.get(p), blocks.spawner) {
            region.furnish(p, spawner(random.pick(&["skeleton", "zombie", "zombie", "spider"])));
        }
        true
    }
}

pub fn spawner(mob: &str) -> Compound {
    let entity = Compound::new().with("id", Nbt::String(format!("minecraft:{mob}")));
    Compound::new()
        .with("id", Nbt::String("minecraft:mob_spawner".to_owned()))
        .with("SpawnData", Nbt::Compound(Compound::new().with("entity", Nbt::Compound(entity))))
}

pub struct Fossil {
    bones: Vec<Arc<Template>>,
    overlays: Vec<Arc<Template>>,
    bone_rules: Vec<Processor>,
    overlay_rules: Vec<Processor>,
    max_empty: i32,
}

impl Fossil {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let mut templates = |key: &str| -> Result<Vec<_>> {
            list(json, key)?.iter().map(|name| library.template(name.as_str().unwrap_or_default())).collect()
        };
        let (bones, overlays) = (templates("fossil_structures")?, templates("overlay_structures")?);
        Ok(Self {
            bones,
            overlays,
            bone_rules: Processor::parse_all(library, field(json, "fossil_processors")?)?,
            overlay_rules: Processor::parse_all(library, field(json, "overlay_processors")?)?,
            max_empty: int(json, "max_empty_corners_allowed")?,
        })
    }
}

impl Feature for Fossil {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let turn = *random.pick(&Turn::ALL);
        let index = random.below(self.bones.len() as i32) as usize;
        let bones = &self.bones[index];
        let (x, z) = (p.x >> 4 << 4, p.z >> 4 << 4);
        let clip = Bounds { min: BlockPos::new(x - 16, MIN_Y, z - 16), max: BlockPos::new(x + 31, MAX_Y - 1, z + 31) };
        let [width, _, depth] = turn.size(bones.size);
        let low = p.offset(-(width / 2), 0, -(depth / 2));
        let mut lowest = p.y;
        for (dx, dz) in (0..width).flat_map(|dx| (0..depth).map(move |dz| (dx, dz))) {
            lowest = lowest.min(region.height(RAW_FLOOR, low.x + dx, low.z + dz));
        }
        let y = (lowest - 15 - random.below(10)).max(MIN_Y + 10);
        let target = turn.anchor(BlockPos::new(low.x, y, low.z), bones.size);

        let bounds = bones.bounds(target, &turn.into());
        let corners = (0..8).filter(|i| {
            let pick = |bit: i32, min: i32, max: i32| if i >> bit & 1 == 0 { min } else { max };
            let x = pick(0, bounds.min.x, bounds.max.x);
            let corner = BlockPos::new(x, pick(1, bounds.min.y, bounds.max.y), pick(2, bounds.min.z, bounds.max.z));
            let state = region.get(corner);
            region.tables.data.is_air(state) || region.tables.is_liquid(state)
        });
        if corners.count() as i32 > self.max_empty {
            return false;
        }
        for (template, rules) in [(bones, &self.bone_rules), (&self.overlays[index], &self.overlay_rules)] {
            let settings = Settings {
                pose: turn.into(),
                clip: Some(clip),
                processors: rules.iter().collect(),
                shares_random: true,
                ..Settings::default()
            };
            template.place(region, random, target, target, &settings);
        }
        true
    }
}

/// Single spring in a rock face.
pub struct Spring {
    fluid: u16,
    needs_floor: bool,
    rocks: usize,
    holes: usize,
    valid: BlockSet,
}

impl Spring {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            fluid: fluid_block(library, field(json, "state")?)?,
            needs_floor: json["requires_block_below"].as_bool().unwrap_or(true),
            rocks: int_or(json, "rock_count", 4) as usize,
            holes: int_or(json, "hole_count", 1) as usize,
            valid: block_set(library.data, field(json, "valid_blocks")?)?,
        })
    }
}

/// The block for a fluid state. A falling source stays a source.
fn fluid_block(library: &Library<'_>, json: &Value) -> Result<u16> {
    let blocks = library.tables.blocks;
    match rc_data::short(json["id"].as_str().or_else(|| json.as_str()).unwrap_or_default()) {
        "water" => Ok(blocks.water),
        "lava" => Ok(blocks.lava),
        other => Err(format!("Unknown fluid {other}")),
    }
}

impl Feature for Spring {
    fn place(&self, region: &mut Region<'_>, _: &mut Random, p: BlockPos) -> bool {
        let valid = |p| self.valid.contains(region.tables.block(region.get(p)));
        if !valid(p.step(UP)) || self.needs_floor && !valid(p.step(DOWN)) || !region.is_air(p) && !valid(p) {
            return false;
        }
        let sides = [WEST, EAST, NORTH, SOUTH, DOWN].map(|face| p.step(face));
        let rocks = sides.iter().filter(|p| valid(**p)).count();
        let holes = sides.iter().filter(|p| region.is_air(**p)).count();
        if rocks != self.rocks || holes != self.holes {
            return false;
        }
        region.set(p, self.fluid);
        region.flow(p);
        true
    }
}

/// Mossy boulders.
pub struct Blob {
    state: u16,
    ground: Test,
}

impl Blob {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            state: block_state(library.data, field(json, "state")?)?,
            ground: Test::parse(library.data, field(json, "can_place_on")?)?,
        })
    }
}

impl Feature for Blob {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, mut p: BlockPos) -> bool {
        while p.y > MIN_Y + 3 && !self.ground.holds(region, p.step(DOWN)) {
            p = p.step(DOWN);
        }
        if p.y <= MIN_Y + 3 {
            return false;
        }
        for _ in 0..3 {
            let [x, y, z] = [0; 3].map(|_: i32| random.below(2));
            let radius = (x + y + z) as f32 * 0.333 + 0.5;
            for near in block_box(p.offset(-x, -y, -z), p.offset(x, y, z)) {
                if distance_squared(near, p) <= f64::from(radius * radius) {
                    region.set(near, self.state);
                }
            }
            let dx = random.below(2) - 1;
            let dy = -random.below(2);
            p = p.offset(dx, dy, random.below(2) - 1);
        }
        true
    }
}

/// Magma blocks on the floor of flooded caves.
pub struct Magma {
    search: i32,
    radius: i32,
    chance: f32,
}

impl Magma {
    pub fn parse(_: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            search: int(json, "floor_search_range")?,
            radius: int(json, "placement_radius_around_floor")?,
            chance: float(json, "placement_probability_per_valid_position")?,
        })
    }
}

impl Feature for Magma {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let water = region.tables.blocks.water;
        let inside = |state: u16| region.tables.is(state, water);
        let Some(column) = region.scan(p, self.search, &inside, &|state| !inside(state)) else { return false };
        let Some(floor) = column.floor else { return false };
        let p = BlockPos::new(p.x, floor, p.z);
        let r = self.radius;
        let mut any = false;
        for p in block_box(p.offset(-r, -r, -r), p.offset(r, r, r)) {
            if random.f32() >= self.chance {
                continue;
            }
            let covers = |face: usize| region.has(p.step(face), state_flags::FULL_OPAQUE);
            if !region.is_empty_or_water(p) && [DOWN, NORTH, EAST, SOUTH, WEST].into_iter().all(covers) {
                region.set(p, region.tables.blocks.magma_block);
                any = true;
            }
        }
        any
    }
}
