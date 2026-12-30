//! From the seed to the bare terrain: biomes, rock, groundwater, surface and caves.

use std::sync::Arc;

use parking_lot::Mutex;
use rc_data::{BlockSet, GameData};
use rc_protocol::BlockPos;
use serde_json::Value;

use super::aquifer::{Aquifer, Fluid};
use super::carver::{Carver, carve};
use super::climate::{Area, BiomeSet, BiomeTree, Biomes, CELLS, Zoom, cell};
use super::density::{Beard, Compiler, Context, Function};
use super::feature::Library;
use super::noise::Volume;
use super::placement::Growth;
use super::proto::{FINAL, Proto, RAW, column, index};
use super::random::{Positional, Random, decoration_seed};
use super::region::Region;
use super::structure::{self, Start, Structures};
use super::surface::Surface;
use super::values::field;
use super::{HEIGHT, MIN_Y, Router, Tables, block_state};
use crate::dim::Dim;

type Result<T> = std::result::Result<T, String>;

/// Climate range in which a good starting point lies
struct Haven(Vec<(Function, [i64; 2])>);

/// Where which biome lies
enum Climate {
    Ranges(BiomeTree),
    /// Main island, highlands, midlands, small islands and barrens of the End
    Islands([u8; 5]),
}

impl Climate {
    fn islands(data: &GameData) -> Result<Self> {
        let find = |name: &str| {
            let id = data.registry_id("minecraft:worldgen/biome", &format!("minecraft:{name}"));
            id.map(|id| id as u8).ok_or_else(|| format!("The biome {name} is missing"))
        };
        let [main, high, mid] = [find("the_end")?, find("end_highlands")?, find("end_midlands")?];
        Ok(Self::Islands([main, high, mid, find("small_end_islands")?, find("end_barrens")?]))
    }

    /// Biomes in the order in which their decoration is sorted
    fn possible(&self, ranges: &[(u16, [i32; 13])]) -> Vec<u8> {
        let mut possible: Vec<u8> = Vec::new();
        match self {
            Self::Islands(biomes) => possible.extend(biomes),
            Self::Ranges(_) => {
                for (biome, _) in ranges {
                    if !possible.contains(&(*biome as u8)) {
                        possible.push(*biome as u8);
                    }
                }
            }
        }
        possible
    }
}

pub struct World {
    pub tables: Tables,
    pub(super) seed: i64,
    pub(super) zoom: Zoom,
    /// What the bare terrain consists of
    stone: u16,
    router: Router,
    surface: Surface,
    aquifer_seeds: Positional,
    climate: Climate,
    /// Cave types per biome
    carvers: Vec<Vec<Carver>>,
    /// If all biomes have the same ones, the origin chunk needs no biome search.
    same_carvers: Option<u8>,
    uncarvable: BlockSet,
    havens: Vec<Haven>,
    pub(super) growth: Growth,
    /// Missing if the world should have no structures.
    pub(crate) structures: Option<Structures>,
    region_seeds: Positional,
    /// Caches waiting for their next use
    contexts: Mutex<Vec<Context<'static>>>,
}

impl World {
    pub fn new(data: &'static GameData, dim: Dim, seed: i64, structures: bool) -> Result<Self> {
        let worldgen = &data.worldgen;
        // Lives only as long as the compilation.
        let rules = &worldgen.rules()?;
        let section = |kind: &str| rules.get(kind).ok_or_else(|| format!("worldgen/{kind} is missing"));
        let (name, ranges) = match dim {
            Dim::Overworld => ("overworld", worldgen.climate.as_slice()),
            Dim::Nether => ("nether", worldgen.nether_climate.as_slice()),
            Dim::End => ("end", &[][..]),
        };
        let climate = match dim {
            Dim::End => Climate::islands(data)?,
            _ => Climate::Ranges(BiomeTree::new(ranges)?),
        };
        let possible = climate.possible(ranges);
        let settings = section("noise_settings")?.get(name).ok_or("The settings of the dimension are missing")?;
        // Nether and End were never switched to the newer random source.
        let old = settings["legacy_random_source"].as_bool().unwrap_or(false);
        let seeds = if old { Random::linear(seed) } else { Random::wide(seed) }.positional();
        let mut compiler = Compiler::new(rules, seeds, old.then_some(seed))?;
        let router = Router::new(&mut compiler, settings)?;
        let surface = Surface::new(data, dim, &mut compiler, seeds, field(settings, "material_rule")?)?;

        let kinds = section("carver")?;
        let carvers: Vec<Vec<Carver>> = section("biome")?
            .values()
            .map(|biome| {
                let names = match &biome["carvers"] {
                    Value::Array(names) => names.as_slice(),
                    single @ Value::String(_) => std::slice::from_ref(single),
                    _ => &[],
                };
                let named = |name: &Value| kinds.get(rc_data::short(name.as_str().unwrap_or_default()));
                names.iter().filter_map(named).map(|json| Carver::parse(json, dim)).collect()
            })
            .collect::<Result<_>>()?;
        let biomes: Vec<&Value> = section("biome")?.values().collect();
        let first = possible.first().copied().unwrap_or(0);
        let same = |b: u8| biomes[usize::from(b)]["carvers"] == biomes[usize::from(first)]["carvers"];
        let same_carvers = possible.iter().all(|biome| same(*biome)).then_some(first);

        let havens = settings["spawn_target"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|target| {
                let parts = target.as_object().ok_or("Spawn area expected")?.iter().map(|(name, range)| {
                    let limit = |i: usize| range[i].as_f64().map(|v| (v as f32 * 10_000.0) as i64);
                    let limits = limit(0).zip(limit(1)).ok_or("Limits of a spawn area are missing")?;
                    Ok((compiler.compile(&Value::from(name.as_str()))?, [limits.0, limits.1]))
                });
                parts.collect::<Result<_>>().map(Haven)
            })
            .collect::<Result<_>>()?;

        let tables = Tables::new(data, dim)?;
        let mut library = Library::new(&tables, rules, seed);
        let growth = Growth::new(&mut library, &possible)?;
        let mut home = BiomeSet::default();
        possible.iter().for_each(|biome| home.insert(*biome));
        let structures = structures.then(|| Structures::new(&mut library, home)).transpose()?;

        Ok(Self {
            tables,
            seed,
            stone: block_state(data, field(settings, "default_block")?)?,
            zoom: Zoom::new(seed),
            router,
            surface,
            aquifer_seeds: seeds.named("minecraft:aquifer").positional(),
            climate,
            carvers,
            same_carvers,
            uncarvable: data.block_set("uncarvable"),
            havens,
            growth,
            structures,
            region_seeds: seeds.named("minecraft:worldgen_region_random").positional(),
            contexts: Mutex::new(Vec::new()),
        })
    }

    /// Lends out an empty cache.
    pub(super) fn with_context<'b, T>(
        &self,
        beard: Option<&'b dyn Beard>,
        work: impl FnOnce(&mut Context<'b>) -> T,
    ) -> T {
        let context = self.contexts.lock().pop().unwrap_or_else(|| Context::new(None));
        let mut context = context.reset(beard);
        let result = work(&mut context);
        self.contexts.lock().push(context.reset(None));
        result
    }

    pub fn biomes(&self, x: i32, z: i32) -> Biomes {
        let volume = Volume::new([4, 96, 4], [x * 16, MIN_Y, z * 16], [4; 3]);
        self.with_context(None, |context| {
            let tree = match &self.climate {
                Climate::Ranges(tree) => tree,
                // One biome per chunk
                Climate::Islands(biomes) => return [self.island(biomes, context, x, z); CELLS],
            };
            let climate = self.router.climate.each_ref().map(|function| function.sample(context, &volume));
            let mut biomes = [0; CELLS];
            let mut last = None;
            for section in 0..24 {
                for (x, y, z) in (0..64).map(|i| (i >> 4, section * 4 + (i >> 2 & 3), i & 3)) {
                    let index = cell(x, y, z);
                    biomes[index] = tree.find(climate.each_ref().map(|axis| axis[index]), &mut last);
                }
            }
            climate.into_iter().for_each(|axis| context.give(axis));
            biomes
        })
    }

    /// Biome of a four-block cube, computed independently of a chunk.
    pub(super) fn biome_at(&self, context: &mut Context<'_>, x: i32, y: i32, z: i32) -> u8 {
        let tree = match &self.climate {
            Climate::Ranges(tree) => tree,
            Climate::Islands(biomes) => return self.island(biomes, context, x >> 2, z >> 2),
        };
        let climate = self.router.climate.each_ref().map(|f| f.at(context, x * 4, y * 4, z * 4));
        tree.find(climate, &mut None)
    }

    /// Biome of a chunk in the End. It follows from the height of the islands.
    fn island(&self, biomes: &[u8; 5], context: &mut Context<'_>, x: i32, z: i32) -> u8 {
        let [main, high, mid, small, barren] = *biomes;
        if i64::from(x).pow(2) + i64::from(z).pow(2) <= 4096 {
            return main;
        }
        let [.., height, _, _] = &self.router.climate;
        match height.at(context, (x * 2 + 1) * 8, 0, (z * 2 + 1) * 8) {
            height if height > 0.25 => high,
            height if height >= -0.0625 => mid,
            height if height < -0.21875 => small,
            _ => barren,
        }
    }

    pub(crate) fn biome_near(&self, p: BlockPos) -> u8 {
        self.biome_at(&mut Context::uncached(), p.x >> 2, p.y >> 2, p.z >> 2)
    }

    /// Biomes at height zero in a square of four-block cubes, row by row in z.
    pub(super) fn biome_plane(&self, left: i32, top: i32, width: i32) -> Vec<u8> {
        let mut context = Context::uncached();
        let cells = (0..width).flat_map(|z| (0..width).map(move |x| (left + x, top + z)));
        cells.map(|(x, z)| self.biome_at(&mut context, x, 0, z)).collect()
    }

    /// Does this apply to every biome in this cuboid?
    pub(super) fn biomes_within(&self, bounds: &super::cells::Bounds, test: impl Fn(u8) -> bool) -> bool {
        let [min, max] = [bounds.min, bounds.max].map(|p| [p.x >> 2, p.y >> 2, p.z >> 2]);
        let mut context = Context::uncached();
        (min[2]..=max[2])
            .all(|z| (min[0]..=max[0]).all(|x| (min[1]..=max[1]).all(|y| test(self.biome_at(&mut context, x, y, z)))))
    }

    /// The range in which terrain is created, for an area of blocks
    const fn volume(&self, [width, depth]: [i32; 2], x: i32, z: i32) -> Volume {
        let dim = self.tables.dim;
        Volume::blocks([width, dim.roof() - dim.min_y(), depth], [x, dim.min_y(), z])
    }

    /// A column of stone and water as it would be without surface, caves and structures.
    pub(super) fn raw_column(&self, x: i32, z: i32) -> Vec<u16> {
        self.with_context(None, |context| {
            let volume = self.volume([1, 1], x, z);
            let mut aquifer = Aquifer::new(&self.router, self.aquifer_seeds, context, &volume, self.tables.dim);
            let density = self.router.density.sample(context, &volume);
            let mut column = vec![self.tables.data.known.air; HEIGHT as usize];
            for y in (0..volume.size[1]).rev() {
                let (density, y) = (density[y as usize], volume.at(1, y));
                column[(y - MIN_Y) as usize] = match density > 0.0 {
                    true => self.stone,
                    false => match aquifer.fill(context, [x, y, z], f64::from(density)).0 {
                        Some(fluid) => self.fluid(fluid),
                        None => self.stone,
                    },
                };
            }
            context.give(density);
            column
        })
    }

    /// First free height above this column.
    pub(super) fn floor(&self, map: usize, x: i32, z: i32) -> i32 {
        let column = self.raw_column(x, z);
        let top = column.iter().rposition(|state| self.tables.opaque.closes(*state, map));
        top.map_or(self.tables.dim.min_y(), |y| MIN_Y + y as i32 + 1)
    }

    /// Builds the terrain of a chunk, still without decoration.
    pub fn terrain(&self, x: i32, z: i32, biomes: Arc<Biomes>, area: &Area<'_>) -> Proto {
        let mut proto = Proto::new(x, z, biomes, self.tables.data.known.air);
        let beard = self.structures.as_ref().and_then(|all| structure::Beard::new(all, &all.around(self, x, z), x, z));
        self.with_context(beard.as_ref().map(|beard| beard as &dyn Beard), |context| {
            let volume = self.volume([16, 16], x * 16, z * 16);
            let mut aquifer = Aquifer::new(&self.router, self.aquifer_seeds, context, &volume, self.tables.dim);
            self.fill(context, &mut aquifer, &volume, &mut proto);
            self.surface.build(&self.tables, &self.router, context, area, &mut proto);
            self.carve(context, &mut aquifer, &mut proto);
        });
        proto.rebuild(&self.tables.opaque, FINAL);
        proto
    }

    /// Decorates the middle one of nine chunks. `watch` sees every feature after it has been
    /// placed.
    pub(super) fn decorate(
        &self,
        chunks: [&mut Proto; 9],
        mut watch: impl FnMut(usize, u16, &mut Region<'_>, &mut Random),
    ) {
        let mut present = BiomeSet::default();
        chunks.iter().flat_map(|chunk| chunk.biomes.iter()).for_each(|biome| present.insert(*biome));
        let origin = BlockPos::new(chunks[4].x * 16, self.tables.dim.min_y(), chunks[4].z * 16);
        let seed = decoration_seed(self.seed, origin.x, origin.z);
        let own = self.region_seeds.at(origin.x, 0, origin.z);
        let mut region = Region::new(&self.tables, self.seed, chunks, self.zoom, own);
        let mut random = Random::narrow(0);
        let starts = self.structures.as_ref().map(|all| all.around(self, region.x, region.z)).unwrap_or_default();
        for step in 0..self.growth.steps.len().max(structure::STEPS.len()) {
            if let Some(structures) = &self.structures {
                self.erect(structures, step, &starts, &mut region, &mut watch);
            }
            let Some(features) = self.growth.steps.get(step) else { continue };
            for index in self.growth.of(step, &present) {
                random.reseed(seed.wrapping_add(i64::from(index)).wrapping_add(10_000 * step as i64));
                features[usize::from(index)].place(&mut region, &mut random, origin);
                watch(step, index, &mut region, &mut random);
            }
        }
    }

    /// Places the structures of a step.
    fn erect(
        &self,
        structures: &Structures,
        step: usize,
        starts: &[Arc<Start>],
        region: &mut Region<'_>,
        watch: &mut impl FnMut(usize, u16, &mut Region<'_>, &mut Random),
    ) {
        let clip = structure::chunk_clip(self.tables.dim, region.x, region.z);
        let mut group = starts.iter().filter(|start| structures.kinds[start.kind].step == step).peekable();
        while let Some(first) = group.peek() {
            let kind = first.kind;
            let number = structures.kinds[kind].index;
            let source = |x: i32, z: i32| {
                let seed = decoration_seed(self.seed, x * 16, z * 16);
                let mut random = Random::narrow(0);
                random.reseed(seed.wrapping_add(number).wrapping_add(10_000 * step as i64));
                random
            };
            let mut random = source(region.x, region.z);
            while let Some(start) = group.next_if(|start| start.kind == kind) {
                start.place(self, region, clip, &mut random, &source(start.x, start.z));
            }
            watch(step, 1000 + number as u16, region, &mut random);
        }
    }

    /// Finishing touches on the middle chunk once the edges are settled too.
    pub(super) fn settle(&self, chunks: [&mut Proto; 9]) {
        let own = Random::narrow(0);
        let (x, z) = (chunks[4].x * 16, chunks[4].z * 16);
        let marks = std::mem::take(&mut chunks[4].marks);
        let mut region = Region::new(&self.tables, self.seed, chunks, self.zoom, own);
        for mark in marks {
            let (column, y) = (mark as i32 / HEIGHT, mark as i32 % HEIGHT + MIN_Y);
            let p = BlockPos::new(x + (column & 15), y, z + (column >> 4));
            let state = region.get(p);
            if self.tables.data.fluid[usize::from(state)] != 0 {
                region.flow(p);
            }
            if !self.tables.is_liquid(state) {
                let settled = region.settle(state, p);
                if settled != state {
                    region.set_quietly(p, settled);
                }
            }
        }
    }

    pub(super) fn forget_contexts(&self) {
        self.structures.iter().for_each(Structures::forget);
        self.contexts.lock().clear();
    }

    #[cfg(test)]
    pub fn stage_times(&self, x: i32, z: i32, biomes: Arc<Biomes>, area: &Area<'_>) -> [f64; 5] {
        let mut proto = Proto::new(x, z, biomes, self.tables.data.known.air);
        let mut times = Vec::new();
        let start = std::time::Instant::now();
        self.with_context(None, |context| {
            let volume = self.volume([16, 16], x * 16, z * 16);
            let mut aquifer = Aquifer::new(&self.router, self.aquifer_seeds, context, &volume, self.tables.dim);
            times.push(start.elapsed());
            let density = self.router.density.sample(context, &volume);
            context.give(density);
            times.push(start.elapsed());
            self.fill(context, &mut aquifer, &volume, &mut proto);
            times.push(start.elapsed());
            self.surface.build(&self.tables, &self.router, context, area, &mut proto);
            times.push(start.elapsed());
            self.carve(context, &mut aquifer, &mut proto);
            times.push(start.elapsed());
        });
        std::array::from_fn(|i| times[i].as_secs_f64() * 1000.0)
    }

    /// Intermediate states for the comparison with the game: filled, covered, carved.
    #[cfg(test)]
    pub fn stages(&self, x: i32, z: i32, biomes: Arc<Biomes>, area: &Area<'_>) -> [Box<[u16]>; 3] {
        let mut proto = Proto::new(x, z, biomes, self.tables.data.known.air);
        self.with_context(None, |context| {
            let volume = self.volume([16, 16], x * 16, z * 16);
            let mut aquifer = Aquifer::new(&self.router, self.aquifer_seeds, context, &volume, self.tables.dim);
            self.fill(context, &mut aquifer, &volume, &mut proto);
            let filled = proto.blocks.clone();
            self.surface.build(&self.tables, &self.router, context, area, &mut proto);
            let covered = proto.blocks.clone();
            self.carve(context, &mut aquifer, &mut proto);
            [filled, covered, proto.blocks]
        })
    }

    const fn fluid(&self, fluid: Fluid) -> u16 {
        let known = &self.tables.data.known;
        match fluid {
            Fluid::Air => known.air,
            Fluid::Water => known.water,
            Fluid::Lava => known.lava,
        }
    }

    fn fill(&self, context: &mut Context<'_>, aquifer: &mut Aquifer<'_>, volume: &Volume, proto: &mut Proto) {
        let density = self.router.density.sample(context, volume);
        let (stone, tall) = (self.stone, volume.size[1]);
        for (i, density) in density.chunks_exact(tall as usize).enumerate() {
            let (x, z) = (i as i32 & 15, i as i32 >> 4);
            let start = column(x, z) * HEIGHT as usize + (volume.min[1] - MIN_Y) as usize;
            for y in (0..tall).rev() {
                let density = density[y as usize];
                let at = [volume.at(0, x), volume.at(1, y), volume.at(2, z)];
                let (fluid, restless) = match density > 0.0 {
                    true => (None, false),
                    false => aquifer.fill(context, at, f64::from(density)),
                };
                let slot = start + y as usize;
                match fluid {
                    None => proto.blocks[slot] = stone,
                    Some(Fluid::Air) => {}
                    Some(fluid) => {
                        proto.blocks[slot] = self.fluid(fluid);
                        if restless {
                            proto.marks.push(slot as u32);
                        }
                    }
                }
            }
        }
        context.give(density);
        proto.rebuild(&self.tables.opaque, RAW);
    }

    fn carve(&self, context: &mut Context<'_>, aquifer: &mut Aquifer<'_>, proto: &mut Proto) {
        let data = self.tables.data;
        let known = &data.known;
        let mut plain = Context::uncached();
        let mask = carve(self.seed, self.tables.dim, proto.x, proto.z, |x, z| {
            let biome = self.same_carvers.unwrap_or_else(|| self.biome_at(&mut plain, x * 4, 0, z * 4));
            &self.carvers[usize::from(biome)]
        });
        let grassy = [known.grass_block, data.parse_state("mycelium").unwrap_or(known.grass_block)]
            .map(|state| data.block_of[usize::from(state)]);
        for (x, z, low, high) in mask.runs() {
            let (bx, bz) = (proto.x * 16 + x, proto.z * 16 + z);
            let mut grass = false;
            for y in (low..=high).rev() {
                let block = data.block_of[usize::from(proto.get(x, y, z))];
                if self.uncarvable.contains(block) {
                    continue;
                }
                grass |= grassy.contains(&block);
                let (Some(fluid), restless) = aquifer.fill(context, [bx, y, bz], 0.0) else { continue };
                proto.set(&self.tables.opaque, RAW, x, y, z, self.fluid(fluid));
                if restless && fluid != Fluid::Air {
                    proto.marks.push(index(x, y, z) as u32);
                }
                if grass && y > MIN_Y && proto.get(x, y - 1, z) == known.dirt {
                    let mut biome =
                        |x, y, z| self.zoom.biome(x, y, z, |x, y, z| self.biome_at(&mut Context::uncached(), x, y, z));
                    let at = [bx, y - 1, bz];
                    let submerged = fluid != Fluid::Air;
                    let top = self.surface.top(&self.tables, &self.router, context, proto, at, submerged, &mut biome);
                    if let Some(state) = top {
                        proto.set(&self.tables.opaque, RAW, x, y - 1, z, state);
                        if data.fluid[usize::from(state)] != 0 {
                            proto.marks.push(index(x, y - 1, z) as u32);
                        }
                    }
                }
            }
        }
    }

    /// Chunk near which new players enter the world.
    pub fn origin(&self) -> (i32, i32) {
        self.with_context(None, |context| {
            let mut fitness = |x: i32, z: i32| {
                let mut nearest = i64::MAX;
                for haven in &self.havens {
                    let sum = haven.0.iter().map(|(function, [min, max])| {
                        let value = (function.at(context, x & !3, 0, z & !3) * 10_000.0) as i64;
                        let gap = (value - max).max(min - value).max(0);
                        gap * gap
                    });
                    nearest = nearest.min(sum.sum());
                }
                nearest * 2048 * 2048 + i64::from(x) * i64::from(x) + i64::from(z) * i64::from(z)
            };
            let mut best = (fitness(0, 0), 0, 0);
            for (reach, stride) in [(2048.0f32, 512.0f32), (512.0, 32.0)] {
                let (cx, cz) = (best.1, best.2);
                let (mut angle, mut radius) = (0.0f32, stride);
                while radius <= reach {
                    let x = cx + (f64::from(angle).sin() * f64::from(radius)) as i32;
                    let z = cz + (f64::from(angle).cos() * f64::from(radius)) as i32;
                    let value = fitness(x, z);
                    if value < best.0 {
                        best = (value, x, z);
                    }
                    angle += stride / radius;
                    if f64::from(angle) > std::f64::consts::TAU {
                        angle = 0.0;
                        radius += stride;
                    }
                }
            }
            (best.1 >> 4, best.2 >> 4)
        })
    }
}
