//! Surface: which block takes the place of the bare stone.
//!
//! The rules are data in the game. They run for every solid block from top to bottom, with
//! knowledge of the biome, the distance to the air above and the water level.

use std::sync::Arc;

use rc_data::GameData;
use serde_json::Value;

use super::climate::{Area, BiomeSet, Temperatures};
use super::density::{Compiler, Context, Function};
use super::noise::{Layers, Volume};
use super::proto::{Proto, RAW, RAW_SURFACE};
use super::random::{Positional, Random};
use super::values::{anchor, field, flag, float, int, kind, list, text};
use super::{MAX_Y, MIN_Y, Router, SEA_LEVEL, Tables, biome_set, block_state};
use crate::dim::Dim;

type Result<T> = std::result::Result<T, String>;

#[derive(Debug)]
enum Rule {
    Block(u16),
    When(Test, Box<Rule>),
    First(Vec<Rule>),
    Vein(usize),
    Bands,
}

#[derive(Debug)]
enum Test {
    Biome(BiomeSet),
    /// Not in caves far below the surface
    Exposed,
    Hole,
    Steep,
    Cold,
    Not(Box<Test>),
    Noise {
        slot: usize,
        noise: Arc<Layers>,
        deep: bool,
        min: f64,
        max: f64,
    },
    Gradient {
        seeds: Positional,
        full: i32,
        none: i32,
    },
    Height {
        y: i32,
        depth: i32,
        stone: bool,
    },
    Water {
        offset: i32,
        depth: i32,
        stone: bool,
    },
    Depth {
        offset: i32,
        depth: bool,
        range: i32,
        ceiling: bool,
    },
}

/// Ore vein that runs through the rock
#[derive(Debug)]
struct Vein {
    density: Function,
    richness: Function,
    gap: Function,
    ore: u16,
    raw: u16,
    raw_chance: f32,
    filler: u16,
}

/// Cache for noise that stays the same per column
const SLOTS: usize = 24;

pub struct Surface {
    rule: Rule,
    veins: Vec<Vein>,
    vein_seeds: Positional,
    seeds: Positional,
    depth: Arc<Layers>,
    secondary: Arc<Layers>,
    bands: [u16; 192],
    band_offset: Arc<Layers>,
    pillars: [Arc<Layers>; 3],
    icebergs: [Arc<Layers>; 3],
    eroded: u8,
    frozen: BiomeSet,
}

struct Builder<'a, 'b> {
    data: &'a GameData,
    dim: Dim,
    compiler: &'b mut Compiler<'a>,
    seeds: Positional,
    veins: Vec<Vein>,
    noises: Vec<String>,
}

impl<'a> Builder<'a, '_> {
    /// Resolves the name of a rule stored elsewhere.
    fn named<'v>(&self, section: &str, json: &'v Value) -> Result<&'v Value>
    where
        'a: 'v,
    {
        let Some(name) = json.as_str() else { return Ok(json) };
        let entries: &'a _ = &self.compiler.rules[section];
        entries.get(rc_data::short(name)).ok_or_else(|| format!("Unknown: {section} {name}"))
    }

    fn rule(&mut self, json: &Value) -> Result<Rule> {
        let json = self.named("material_rule", json)?;
        Ok(match kind(json)? {
            "block" => Rule::Block(block_state(self.data, field(json, "result_state")?)?),
            "condition" => {
                let test = self.test(field(json, "if_true")?)?;
                Rule::When(test, Box::new(self.rule(field(json, "then_run")?)?))
            }
            "sequence" => Rule::First(list(json, "sequence")?.iter().map(|r| self.rule(r)).collect::<Result<_>>()?),
            "bandlands" => Rule::Bands,
            "ore_vein" => {
                let state = |key: &str| block_state(self.data, field(json, key)?);
                let (ore, raw, filler) = (state("ore_block")?, state("raw_ore_block")?, state("filler_block")?);
                self.veins.push(Vein {
                    density: self.compiler.compile(field(json, "density")?)?,
                    richness: self.compiler.compile(field(json, "richness")?)?,
                    gap: self.compiler.compile(field(json, "filler_gap")?)?,
                    ore,
                    raw,
                    raw_chance: float(json, "raw_ore_chance")?,
                    filler,
                });
                Rule::Vein(self.veins.len() - 1)
            }
            other => return Err(format!("Unknown surface rule {other}")),
        })
    }

    fn test(&mut self, json: &Value) -> Result<Test> {
        let json = self.named("material_condition", json)?;
        Ok(match kind(json)? {
            "above_preliminary_surface" => Test::Exposed,
            "hole" => Test::Hole,
            "steep" => Test::Steep,
            "temperature" => Test::Cold,
            "biome" => Test::Biome(biome_set(self.data, field(json, "biome_is")?)?),
            "not" => Test::Not(Box::new(self.test(field(json, "invert")?)?)),
            "noise_threshold" => {
                let name = text(json, "noise")?;
                let deep = flag(json, "is_3d");
                let slot = self.noises.iter().position(|n| n == name).unwrap_or_else(|| {
                    self.noises.push(name.to_owned());
                    self.noises.len() - 1
                });
                if slot >= SLOTS {
                    return Err("Too many noises in the surface rules".to_owned());
                }
                let limit = |key: &str| field(json, key)?.as_f64().ok_or_else(|| format!("{key} is not a number"));
                let noise = self.compiler.noise(field(json, "noise")?)?;
                Test::Noise { slot, noise, deep, min: limit("min_threshold")?, max: limit("max_threshold")? }
            }
            "vertical_gradient" => Test::Gradient {
                seeds: self.seeds.named(text(json, "random_name")?).positional(),
                full: anchor(field(json, "true_at_and_below")?, self.dim)?,
                none: anchor(field(json, "false_at_and_above")?, self.dim)?,
            },
            "y_above" => Test::Height {
                y: anchor(field(json, "anchor")?, self.dim)?,
                depth: int(json, "surface_depth_multiplier")?,
                stone: flag(json, "add_stone_depth"),
            },
            "water" => Test::Water {
                offset: int(json, "offset")?,
                depth: int(json, "surface_depth_multiplier")?,
                stone: flag(json, "add_stone_depth"),
            },
            "stone_depth" => Test::Depth {
                offset: int(json, "offset")?,
                depth: flag(json, "add_surface_depth"),
                range: int(json, "secondary_depth_range")?,
                ceiling: text(json, "surface_type")? == "ceiling",
            },
            other => return Err(format!("Unknown surface condition {other}")),
        })
    }
}

/// Everything the rules know about the current position.
struct Site<'a> {
    surface: &'a Surface,
    router: &'a Router,
    temperatures: &'a Temperatures,
    biomes: &'a mut dyn FnMut(i32, i32, i32) -> u8,
    present: BiomeSet,
    volume: Volume,
    /// Density and richness of the veins for the whole area
    veins: Vec<[Vec<f32>; 2]>,
    tops: Option<Vec<f32>>,

    x: i32,
    z: i32,
    slope: [i32; 2],
    depth: i32,
    secondary: Option<f64>,
    lowest: Option<i32>,
    noises: [Option<f64>; SLOTS],

    y: i32,
    above: i32,
    below: i32,
    water: Option<i32>,
    biome: Option<u8>,
}

impl<'a> Site<'a> {
    fn new(
        surface: &'a Surface,
        router: &'a Router,
        temperatures: &'a Temperatures,
        context: &mut Context<'_>,
        volume: Volume,
        present: BiomeSet,
        biomes: &'a mut dyn FnMut(i32, i32, i32) -> u8,
    ) -> Self {
        let veins = surface
            .veins
            .iter()
            .map(|vein| [vein.density.sample(context, &volume), vein.richness.sample(context, &volume)])
            .collect();
        Self {
            surface,
            router,
            temperatures,
            biomes,
            present,
            volume,
            veins,
            tops: None,
            x: 0,
            z: 0,
            slope: [0; 2],
            depth: 0,
            secondary: None,
            lowest: None,
            noises: [None; SLOTS],
            y: 0,
            above: 0,
            below: 0,
            water: None,
            biome: None,
        }
    }

    fn enter_column(&mut self, x: i32, z: i32, slope: [i32; 2]) {
        (self.x, self.z, self.slope) = (x, z, slope);
        let noise = f64::from(self.surface.depth.at(f64::from(x), 0.0, f64::from(z)));
        self.depth = (noise * 2.75 + 3.0 + self.surface.seeds.at(x, 0, z).f64() * 0.25) as i32;
        self.secondary = None;
        self.lowest = None;
        self.noises = [None; SLOTS];
    }

    fn enter_block(&mut self, y: i32, above: i32, below: i32, water: Option<i32>) {
        (self.y, self.above, self.below, self.water, self.biome) = (y, above, below, water, None);
    }

    fn lowest(&mut self, context: &mut Context<'_>) -> i32 {
        if let Some(y) = self.lowest {
            return y;
        }
        let flat =
            Volume::blocks([self.volume.size[0], 1, self.volume.size[2]], [self.volume.min[0], 0, self.volume.min[2]]);
        let top = match flat.index_of([self.x, 0, self.z]) {
            Some(index) => self.tops.get_or_insert_with(|| self.router.chunk_surface.sample(context, &flat))[index],
            None => self.router.chunk_surface.at(context, self.x, 0, self.z),
        };
        let y = top.floor() as i32 + self.depth - 8;
        self.lowest = Some(y);
        y
    }

    fn biome(&mut self) -> u8 {
        *self.biome.get_or_insert_with(|| (self.biomes)(self.x, self.y, self.z))
    }

    fn vein(&self, context: &mut Context<'_>, slot: usize) -> Option<u16> {
        let vein = &self.surface.veins[slot];
        let at = [self.x, self.y, self.z];
        let index = self.volume.index_of(at);
        let mut value = |part: usize, function: &Function| match index {
            Some(index) => self.veins[slot][part][index],
            None => function.at(context, at[0], at[1], at[2]),
        };
        let density = value(0, &vein.density);
        if density <= 0.0 {
            return None;
        }
        let mut random = self.surface.vein_seeds.at(at[0], at[1], at[2]);
        if random.f32() > density {
            return None;
        }
        let richness = value(1, &vein.richness);
        if random.f32() < richness && vein.gap.at(context, at[0], at[1], at[2]) < 0.0 {
            return Some(if random.f32() < vein.raw_chance { vein.raw } else { vein.ore });
        }
        Some(vein.filler)
    }

    fn apply(&mut self, context: &mut Context<'_>, rule: &Rule) -> Option<u16> {
        match rule {
            Rule::Block(state) => Some(*state),
            Rule::When(test, then) => self.holds(context, test).then(|| self.apply(context, then)).flatten(),
            Rule::First(rules) => rules.iter().find_map(|rule| self.apply(context, rule)),
            Rule::Vein(slot) => self.vein(context, *slot),
            Rule::Bands => Some(self.surface.band(self.x, self.y, self.z)),
        }
    }

    fn holds(&mut self, context: &mut Context<'_>, test: &Test) -> bool {
        match test {
            Test::Biome(set) => {
                if set.0 & self.present.0 == 0 {
                    return false;
                }
                self.present.0 & !set.0 == 0 || set.contains(self.biome())
            }
            Test::Exposed => self.y >= self.lowest(context),
            Test::Hole => self.depth <= 0,
            Test::Steep => self.slope[0] <= -4 || self.slope[1] >= 4,
            Test::Cold => {
                let biome = self.biome();
                self.temperatures.is_cold(biome, self.x, self.y, self.z)
            }
            Test::Not(test) => !self.holds(context, test),
            Test::Noise { slot, noise, deep, min, max } => {
                let (x, z) = (f64::from(self.x), f64::from(self.z));
                let value = match deep {
                    true => f64::from(noise.at(x, f64::from(self.y), z)),
                    false => *self.noises[*slot].get_or_insert_with(|| f64::from(noise.at(x, 0.0, z))),
                };
                value >= *min && value <= *max
            }
            Test::Gradient { seeds, full, none } => {
                if self.y <= *full || self.y >= *none {
                    return self.y <= *full;
                }
                let share = f64::from(self.y - full) / f64::from(none - full);
                f64::from(seeds.at(self.x, self.y, self.z).f32()) < 1.0 + share * (0.0 - 1.0)
            }
            Test::Height { y, depth, stone } => self.y + if *stone { self.above } else { 0 } >= y + self.depth * depth,
            Test::Water { offset, depth, stone } => self.water.is_none_or(|water| {
                self.y + if *stone { self.above } else { 0 } >= water + offset + self.depth * depth
            }),
            Test::Depth { offset, depth, range, ceiling } => {
                let stone = if *ceiling { self.below } else { self.above };
                let extra = match range {
                    0 => 0,
                    range => {
                        let noise = *self.secondary.get_or_insert_with(|| {
                            f64::from(self.surface.secondary.at(f64::from(self.x), 0.0, f64::from(self.z)))
                        });
                        ((noise + 1.0) / 2.0 * f64::from(*range)) as i32
                    }
                };
                stone <= 1 + offset + if *depth { self.depth } else { 0 } + extra
            }
        }
    }
}

impl Surface {
    pub fn new<'a>(
        data: &'a GameData,
        dim: Dim,
        compiler: &mut Compiler<'a>,
        seeds: Positional,
        rule: &Value,
    ) -> Result<Self> {
        let mut noise = |name: &str| compiler.noise(&Value::from(format!("minecraft:{name}")));
        let [depth, secondary, band_offset] =
            [noise("surface")?, noise("surface_secondary")?, noise("clay_bands_offset")?];
        let pillars = [noise("badlands_surface")?, noise("badlands_pillar")?, noise("badlands_pillar_roof")?];
        let icebergs = [noise("iceberg_surface")?, noise("iceberg_pillar")?, noise("iceberg_pillar_roof")?];
        let mut builder = Builder { data, dim, compiler, seeds, veins: Vec::new(), noises: Vec::new() };
        let rule = builder.rule(rule)?;
        let frozen = ["minecraft:frozen_ocean", "minecraft:deep_frozen_ocean"];
        Ok(Self {
            rule,
            veins: builder.veins,
            vein_seeds: seeds.named("minecraft:ore").positional(),
            seeds,
            depth,
            secondary,
            bands: bands(data, &mut seeds.named("minecraft:clay_bands"))?,
            band_offset,
            pillars,
            icebergs,
            eroded: data.registry_id("minecraft:worldgen/biome", "minecraft:eroded_badlands").unwrap_or(-1) as u8,
            frozen: biome_set(data, &Value::from(frozen.to_vec()))?,
        })
    }

    fn band(&self, x: i32, y: i32, z: i32) -> u16 {
        let shift = f64::from(self.band_offset.at(f64::from(x), 0.0, f64::from(z)) * 4.0);
        self.bands[(y + (shift + 0.5).floor() as i32).rem_euclid(192) as usize]
    }

    pub fn build(
        &self,
        tables: &Tables,
        router: &Router,
        context: &mut Context<'_>,
        area: &Area<'_>,
        proto: &mut Proto,
    ) {
        let highest = proto.heights[RAW_SURFACE].iter().max().copied().map_or(MIN_Y, i32::from) - 1;
        let sections = (highest - MIN_Y).div_euclid(16) + 1;
        let (min_x, min_z) = (proto.x * 16, proto.z * 16);
        let volume = Volume::blocks([16, (sections * 16).max(1), 16], [min_x, MIN_Y, min_z]);
        let mut biomes = |x, y, z| area.block(x, y, z);
        let mut site = Site::new(self, router, &tables.temperatures, context, volume, area.present(), &mut biomes);
        for (x, z) in (0..16).flat_map(|x| (0..16).map(move |z| (x, z))) {
            let (bx, bz) = (min_x + x, min_z + z);
            let start = proto.height(RAW_SURFACE, x, z);
            let biome = area.block(bx, start, bz);
            if biome == self.eroded {
                self.raise_pillar(tables, proto, bx, bz, start);
            }
            site.enter_column(bx, bz, slope(proto, x, z));

            let mut above = 0;
            let mut water = None;
            let mut ceiling = i32::MAX;
            for y in (MIN_Y..proto.height(RAW_SURFACE, x, z)).rev() {
                let state = proto.get(x, y, z);
                if tables.data.is_air(state) {
                    above = 0;
                    water = None;
                } else if tables.data.fluid[usize::from(state)] != 0 {
                    water = water.or(Some(y + 1));
                } else {
                    if ceiling >= y {
                        let below = &proto.column(x, z)[..(y - MIN_Y) as usize];
                        let gap = below
                            .iter()
                            .rposition(|s| tables.data.is_air(*s) || tables.data.fluid[usize::from(*s)] != 0);
                        ceiling = gap.map_or(tables.dim.min_y(), |i| MIN_Y + i as i32 + 1);
                    }
                    above += 1;
                    site.enter_block(y, above, y - ceiling + 1, water);
                    if let Some(state) = site.apply(context, &self.rule) {
                        place(tables, proto, x, y, z, state);
                    }
                }
            }
            if self.frozen.contains(biome) {
                let lowest = site.lowest(context);
                self.raise_iceberg(tables, proto, biome, bx, bz, start, lowest);
            }
        }
        let Site { veins, tops, .. } = site;
        veins.into_iter().flatten().chain(tops).for_each(|buffer| context.give(buffer));
    }

    /// Covering for a block that was only exposed to the air by a cave.
    pub fn top(
        &self,
        tables: &Tables,
        router: &Router,
        context: &mut Context<'_>,
        proto: &Proto,
        at: [i32; 3],
        submerged: bool,
        biomes: &mut dyn FnMut(i32, i32, i32) -> u8,
    ) -> Option<u16> {
        let volume = Volume::blocks([1; 3], at);
        let everywhere = BiomeSet(u128::MAX);
        let mut site = Site::new(self, router, &tables.temperatures, context, volume, everywhere, biomes);
        site.enter_column(at[0], at[2], slope(proto, at[0] & 15, at[2] & 15));
        site.enter_block(at[1], 1, 1, submerged.then_some(at[1] + 1));
        site.apply(context, &self.rule)
    }

    /// Stone columns of the eroded badlands
    fn raise_pillar(&self, tables: &Tables, proto: &mut Proto, x: i32, z: i32, height: i32) {
        let (fx, fz) = (f64::from(x), f64::from(z));
        let [surface, pillar, roof] = &self.pillars;
        let bulk =
            (f64::from(surface.at(fx, 0.0, fz)) * 8.25).abs().min(f64::from(pillar.at(fx * 0.2, 0.0, fz * 0.2) * 15.0));
        if bulk <= 0.0 {
            return;
        }
        let floor = (f64::from(roof.at(fx * 0.75, 0.0, fz * 0.75)) * 1.5).abs();
        let top = (64.0 + (bulk * bulk * 2.5).min((floor * 50.0).ceil() + 24.0)).floor() as i32;
        if height > top {
            return;
        }
        let known = &tables.data.known;
        for y in (MIN_Y..=top).rev() {
            match proto.get(x, y, z) {
                state if state == known.stone => break,
                state if tables.data.fluid[usize::from(state)] == 1 => return,
                _ => {}
            }
        }
        for y in (MIN_Y..=top).rev() {
            if !tables.data.is_air(proto.get(x, y, z)) {
                break;
            }
            place(tables, proto, x, y, z, known.stone);
        }
    }

    #[expect(clippy::too_many_arguments, reason = "everything describes the same column")]
    fn raise_iceberg(&self, tables: &Tables, proto: &mut Proto, biome: u8, x: i32, z: i32, height: i32, lowest: i32) {
        let (fx, fz) = (f64::from(x), f64::from(z));
        let [surface, pillar, roof] = &self.icebergs;
        let bulk = (f64::from(surface.at(fx, 0.0, fz)) * 8.25)
            .abs()
            .min(f64::from(pillar.at(fx * 1.28, 0.0, fz * 1.28) * 15.0));
        if bulk <= 1.8 {
            return;
        }
        let roof = (f64::from(roof.at(fx * 1.17, 0.0, fz * 1.17)) * 1.5).abs();
        let mut top = (bulk * bulk * 1.2).min((roof * 40.0).ceil() + 14.0);
        if tables.temperatures.at(biome, x, SEA_LEVEL, z) > 0.1 {
            top -= 2.0;
        }
        if top <= 2.0 {
            return;
        }
        let bottom = f64::from(SEA_LEVEL) - top - 7.0;
        let top = top + f64::from(SEA_LEVEL);
        let mut random = self.seeds.at(x, 0, z);
        let thickness = 2 + random.below(4);
        let snow_line = SEA_LEVEL + 18 + random.below(10);
        let mut snow = 0;
        let known = &tables.data.known;
        for y in (lowest..=height.max(top as i32 + 1)).rev() {
            let state = if (MIN_Y..MAX_Y).contains(&y) { proto.get(x, y, z) } else { known.air };
            let air = tables.data.is_air(state) && y < top as i32;
            let water = tables.data.block(state).default_state == known.water && y > bottom as i32 && y < SEA_LEVEL;
            if air && random.f64() > 0.01 || water && random.f64() > 0.15 {
                let snowy = snow <= thickness && y > snow_line;
                snow += i32::from(snowy);
                if (MIN_Y..MAX_Y).contains(&y) {
                    place(tables, proto, x, y, z, if snowy { known.snow_block } else { known.packed_ice });
                }
            }
        }
    }
}

fn place(tables: &Tables, proto: &mut Proto, x: i32, y: i32, z: i32, state: u16) {
    proto.set(&tables.opaque, RAW, x, y, z, state);
    if tables.data.fluid[usize::from(state)] != 0 {
        proto.marks.push(super::proto::index(x, y, z) as u32);
    }
}

fn slope(proto: &Proto, x: i32, z: i32) -> [i32; 2] {
    let height = |x, z| proto.height(RAW_SURFACE, x, z);
    [height((x + 1).min(15), z) - height((x - 1).max(0), z), height(x, (z + 1).min(15)) - height(x, (z - 1).max(0))]
}

/// Color layers of the badlands
fn bands(data: &GameData, random: &mut Random) -> Result<[u16; 192]> {
    let color = |name: &str| {
        let name = if name.is_empty() { "terracotta".to_owned() } else { format!("{name}_terracotta") };
        data.parse_state(&name).ok_or_else(|| format!("Block {name} is missing"))
    };
    let mut bands = [color("")?; 192];
    let mut i = 0;
    while i < 192 {
        i += random.below(5) as usize + 1;
        if i < 192 {
            bands[i] = color("orange")?;
        }
        i += 1;
    }
    for (width, name) in [(1, "yellow"), (2, "brown"), (1, "red")] {
        let state = color(name)?;
        for _ in 0..random.between(6, 15) {
            let width = width + random.below(3) as usize;
            let start = random.below(192) as usize;
            bands[start..(start + width).min(192)].fill(state);
        }
    }
    let (white, gray) = (color("white")?, color("light_gray")?);
    let count = random.between(9, 15);
    let mut start = 0;
    for _ in 0..count {
        if start >= 192 {
            break;
        }
        bands[start] = white;
        if start > 1 && random.coin() {
            bands[start - 1] = gray;
        }
        if start + 1 < 192 && random.coin() {
            bands[start + 1] = gray;
        }
        start += random.below(16) as usize + 4;
    }
    Ok(bands)
}
