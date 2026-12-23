//! Vom Seed zum nackten Gelaende: Biome, Gestein, Grundwasser, Oberflaeche und Hoehlen.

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
use super::surface::Surface;
use super::values::{field, list};
use super::{HEIGHT, MIN_Y, Router, Tables};

type Result<T> = std::result::Result<T, String>;

/// Klimabereich, in dem ein guter Startpunkt liegt
struct Haven(Vec<(Function, [i64; 2])>);

pub struct Overworld {
    pub tables: Tables,
    pub(super) seed: i64,
    pub(super) zoom: Zoom,
    router: Router,
    surface: Surface,
    aquifer_seeds: Positional,
    tree: BiomeTree,
    /// Hoehlenarten je Biom
    carvers: Vec<Vec<Carver>>,
    /// Haben alle Biome dieselben, braucht der Ursprungschunk keine Biomsuche.
    same_carvers: Option<u8>,
    uncarvable: BlockSet,
    havens: Vec<Haven>,
    pub(super) growth: Growth,
    region_seeds: Positional,
    /// Zwischenspeicher, die auf ihre naechste Verwendung warten
    contexts: Mutex<Vec<Context<'static>>>,
}

impl Overworld {
    pub fn new(data: &'static GameData, seed: i64) -> Result<Self> {
        let worldgen = &data.worldgen;
        let section = |kind: &str| worldgen.entries.get(kind).ok_or_else(|| format!("Es fehlt worldgen/{kind}"));
        let settings = section("noise_settings")?.get("overworld").ok_or("Einstellungen der Oberwelt fehlen")?;
        let seeds = Random::wide(seed).positional();
        let mut compiler = Compiler::new(worldgen, seeds)?;
        let router = Router::new(&mut compiler, settings)?;
        let surface = Surface::new(data, &mut compiler, seeds, field(settings, "material_rule")?)?;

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
                names.iter().filter_map(named).map(Carver::parse).collect()
            })
            .collect::<Result<_>>()?;
        let mut possible = BiomeSet::default();
        worldgen.climate.iter().for_each(|(biome, _)| possible.insert(*biome as u8));
        let biomes: Vec<&Value> = section("biome")?.values().collect();
        let first = possible.iter().next().unwrap_or(0);
        let same = |b: u8| biomes[usize::from(b)]["carvers"] == biomes[usize::from(first)]["carvers"];
        let same_carvers = possible.iter().all(same).then_some(first);

        let havens = list(settings, "spawn_target")?
            .iter()
            .map(|target| {
                let parts = target.as_object().ok_or("Startbereich erwartet")?.iter().map(|(name, range)| {
                    let limit = |i: usize| range[i].as_f64().map(|v| (v as f32 * 10_000.0) as i64);
                    let limits = limit(0).zip(limit(1)).ok_or("Grenzen eines Startbereichs fehlen")?;
                    Ok((compiler.compile(&Value::from(name.as_str()))?, [limits.0, limits.1]))
                });
                parts.collect::<Result<_>>().map(Haven)
            })
            .collect::<Result<_>>()?;

        let tables = Tables::new(data)?;
        let mut possible: Vec<u8> = Vec::new();
        for (biome, _) in &worldgen.climate {
            if !possible.contains(&(*biome as u8)) {
                possible.push(*biome as u8);
            }
        }
        let growth = Growth::new(&mut Library::new(&tables, seed), &possible)?;

        Ok(Self {
            tables,
            seed,
            zoom: Zoom::new(seed),
            router,
            surface,
            aquifer_seeds: seeds.named("minecraft:aquifer").positional(),
            tree: BiomeTree::new(worldgen)?,
            carvers,
            same_carvers,
            uncarvable: data.block_set("uncarvable"),
            havens,
            growth,
            region_seeds: seeds.named("minecraft:worldgen_region_random").positional(),
            contexts: Mutex::new(Vec::new()),
        })
    }

    /// Leiht einen leeren Zwischenspeicher aus.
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
            let climate = self.router.climate.each_ref().map(|function| function.sample(context, &volume));
            let mut biomes = [0; CELLS];
            let mut last = None;
            for section in 0..24 {
                for (x, y, z) in (0..64).map(|i| (i >> 4, section * 4 + (i >> 2 & 3), i & 3)) {
                    let index = cell(x, y, z);
                    biomes[index] = self.tree.find(climate.each_ref().map(|axis| axis[index]), &mut last);
                }
            }
            climate.into_iter().for_each(|axis| context.give(axis));
            biomes
        })
    }

    /// Biom eines Vierer-Wuerfels, unabhaengig von einem Chunk berechnet.
    pub(super) fn biome_at(&self, context: &mut Context<'_>, x: i32, y: i32, z: i32) -> u8 {
        let climate = self.router.climate.each_ref().map(|f| f.at(context, x * 4, y * 4, z * 4));
        self.tree.find(climate, &mut None)
    }

    /// Baut das Gelaende eines Chunks, noch ohne Bewuchs.
    pub fn terrain(&self, x: i32, z: i32, biomes: Arc<Biomes>, area: &Area<'_>, beard: Option<&dyn Beard>) -> Proto {
        let mut proto = Proto::new(x, z, biomes, self.tables.data.known.air);
        self.with_context(beard, |context| {
            let volume = Volume::blocks([16, HEIGHT, 16], [x * 16, MIN_Y, z * 16]);
            let mut aquifer = Aquifer::new(&self.router, self.aquifer_seeds, context, &volume);
            self.fill(context, &mut aquifer, &volume, &mut proto);
            self.surface.build(&self.tables, &self.router, context, area, &mut proto);
            self.carve(context, &mut aquifer, &mut proto);
        });
        proto.rebuild(&self.tables.opaque, FINAL);
        proto
    }

    /// Laesst den mittleren von neun Chunks bewachsen. `watch` sieht jedes Merkmal, nachdem es gesetzt ist.
    pub(super) fn decorate(
        &self,
        chunks: [&mut Proto; 9],
        mut watch: impl FnMut(usize, u16, &mut Region<'_>, &mut Random),
    ) {
        let mut present = BiomeSet::default();
        chunks.iter().flat_map(|chunk| chunk.biomes.iter()).for_each(|biome| present.insert(*biome));
        let origin = BlockPos::new(chunks[4].x * 16, MIN_Y, chunks[4].z * 16);
        let seed = decoration_seed(self.seed, origin.x, origin.z);
        let own = self.region_seeds.at(origin.x, 0, origin.z);
        let mut region = Region::new(&self.tables, self.seed, chunks, self.zoom, own);
        let mut random = Random::narrow(0);
        for (step, features) in self.growth.steps.iter().enumerate() {
            for index in self.growth.of(step, &present) {
                random.reseed(seed.wrapping_add(i64::from(index)).wrapping_add(10_000 * step as i64));
                features[usize::from(index)].place(&mut region, &mut random, origin);
                watch(step, index, &mut region, &mut random);
            }
        }
    }

    /// Letzter Schliff am mittleren Chunk, sobald auch die Raender feststehen.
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
        self.contexts.lock().clear();
    }

    #[cfg(test)]
    pub fn stage_times(&self, x: i32, z: i32, biomes: Arc<Biomes>, area: &Area<'_>) -> [f64; 5] {
        let mut proto = Proto::new(x, z, biomes, self.tables.data.known.air);
        let mut times = Vec::new();
        let start = std::time::Instant::now();
        self.with_context(None, |context| {
            let volume = Volume::blocks([16, HEIGHT, 16], [x * 16, MIN_Y, z * 16]);
            let mut aquifer = Aquifer::new(&self.router, self.aquifer_seeds, context, &volume);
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

    /// Zwischenstaende fuer den Vergleich mit dem Spiel: gefuellt, belegt, ausgehoehlt.
    #[cfg(test)]
    pub fn stages(&self, x: i32, z: i32, biomes: Arc<Biomes>, area: &Area<'_>) -> [Box<[u16]>; 3] {
        let mut proto = Proto::new(x, z, biomes, self.tables.data.known.air);
        self.with_context(None, |context| {
            let volume = Volume::blocks([16, HEIGHT, 16], [x * 16, MIN_Y, z * 16]);
            let mut aquifer = Aquifer::new(&self.router, self.aquifer_seeds, context, &volume);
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
        let stone = self.tables.data.known.stone;
        for (i, density) in density.chunks_exact(HEIGHT as usize).enumerate() {
            let (x, z) = (i as i32 & 15, i as i32 >> 4);
            let start = column(x, z) * HEIGHT as usize;
            for y in (0..HEIGHT).rev() {
                let density = density[y as usize];
                let at = [volume.at(0, x), MIN_Y + y, volume.at(2, z)];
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
        let mask = carve(self.seed, proto.x, proto.z, |x, z| {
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

    /// Chunk, in dessen Naehe neue Spieler die Welt betreten.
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
