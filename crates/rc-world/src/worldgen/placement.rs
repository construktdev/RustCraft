//! Where features go: placement rules, their order and the decoration of a chunk.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rc_protocol::BlockPos;
use serde_json::Value;

use super::climate::BiomeSet;
use super::feature::{Feature, Library};
use super::predicate::Test;
use super::proto::{FLOOR, MOTION, NO_LEAVES, RAW_FLOOR, RAW_SURFACE, SURFACE};
use super::random::Random;
use super::region::Region;
use super::shape::face_of;
use super::values::{Heights, Ints, field, float, int, int_or, kind, list, text};

type Result<T> = std::result::Result<T, String>;

pub fn height_map(name: &str) -> Result<usize> {
    Ok(match name {
        "WORLD_SURFACE_WG" => RAW_SURFACE,
        "OCEAN_FLOOR_WG" => RAW_FLOOR,
        "WORLD_SURFACE" => SURFACE,
        "OCEAN_FLOOR" => FLOOR,
        "MOTION_BLOCKING" => MOTION,
        "MOTION_BLOCKING_NO_LEAVES" => NO_LEAVES,
        other => return Err(format!("Unknown height map {other}")),
    })
}

/// A rule turns one position into none, one or several.
enum Modifier {
    Count(Ints),
    NoiseThreshold {
        level: f64,
        below: i32,
        above: i32,
    },
    NoiseCount {
        ratio: i32,
        factor: f64,
        offset: f64,
    },
    /// Only in biomes the feature belongs to
    Biome(BiomeSet),
    Square,
    Filter(Test),
    Surface(usize),
    Offset([Ints; 3]),
    Height(Heights),
    Chance(f32),
    WaterDepth(i32),
    Scan {
        face: usize,
        target: Test,
        through: Test,
        steps: i32,
    },
    NearSurface {
        map: usize,
        min: i32,
        max: i32,
    },
    /// So many on every floor, one below the other
    Layers(Ints),
    OneOf(Vec<Modifier>),
    /// Only these positions, each in its own chunk
    Fixed(Vec<BlockPos>),
    Cuboid {
        width: Ints,
        height: Ints,
        edges: bool,
        interior: bool,
    },
}

enum Places {
    One(BlockPos),
    None,
    Many(Vec<BlockPos>),
}

impl Modifier {
    fn parse(library: &Library<'_>, json: &Value, biomes: BiomeSet) -> Result<Self> {
        let data = library.data;
        let ints = |key: &str| Ints::parse(field(json, key)?);
        let double = |key: &str| field(json, key)?.as_f64().ok_or_else(|| format!("{key} is not a number"));
        let map = |key: &str| height_map(text(json, key)?);
        Ok(match kind(json)? {
            "count" => Self::Count(ints("count")?),
            "noise_threshold_count" => Self::NoiseThreshold {
                level: double("noise_level")?,
                below: int(json, "below_noise")?,
                above: int(json, "above_noise")?,
            },
            "noise_based_count" => Self::NoiseCount {
                ratio: int(json, "noise_to_count_ratio")?,
                factor: double("noise_factor")?,
                offset: json["noise_offset"].as_f64().unwrap_or(0.0),
            },
            "count_on_every_layer" => Self::Layers(ints("count")?),
            "biome" => Self::Biome(biomes),
            "in_square" => Self::Square,
            "block_predicate_filter" => Self::Filter(Test::parse(data, field(json, "predicate")?)?),
            "heightmap" => Self::Surface(map("heightmap")?),
            "offset" => Self::Offset([ints("x")?, ints("y")?, ints("z")?]),
            "height_range" => Self::Height(Heights::parse(field(json, "height")?, library.tables.dim)?),
            "rarity_filter" => Self::Chance(1.0 / int(json, "chance")? as f32),
            "random_chance" => Self::Chance(float(json, "chance")?),
            "surface_water_depth_filter" => Self::WaterDepth(int(json, "max_water_depth")?),
            "environment_scan" => Self::Scan {
                face: face_of(text(json, "direction_of_search")?).ok_or("Unknown search direction")?,
                target: Test::parse(data, field(json, "target_condition")?)?,
                through: Test::optional(data, json, "allowed_search_condition")?,
                steps: int(json, "max_steps")?,
            },
            "surface_relative_threshold_filter" => Self::NearSurface {
                map: map("heightmap")?,
                min: int_or(json, "min_inclusive", i32::MIN),
                max: int_or(json, "max_inclusive", i32::MAX),
            },
            "randomly_selected" => {
                let parts = list(json, "placements")?.iter().map(|part| Self::parse(library, part, biomes));
                Self::OneOf(parts.collect::<Result<_>>()?)
            }
            "fixed_placement" => {
                let read = |p: &Value| Some([0, 1, 2].map(|i| p[i].as_i64().map(|v| v as i32)));
                let place = |p: &Value| match read(p) {
                    Some([Some(x), Some(y), Some(z)]) => Ok(BlockPos::new(x, y, z)),
                    _ => Err(format!("Position expected: {p}")),
                };
                Self::Fixed(list(json, "positions")?.iter().map(place).collect::<Result<_>>()?)
            }
            "cuboid" => Self::Cuboid {
                width: ints("xz_size")?,
                height: ints("y_size")?,
                edges: json["include_edges"].as_bool().unwrap_or(true),
                interior: json["include_interior"].as_bool().unwrap_or(true),
            },
            other => return Err(format!("Unknown placement rule {other}")),
        })
    }

    fn apply(&self, region: &Region<'_>, random: &mut Random, p: BlockPos) -> Places {
        let keep = |keep: bool| if keep { Places::One(p) } else { Places::None };
        let repeat = |count: i32| match count {
            ..=0 => Places::None,
            1 => Places::One(p),
            _ => Places::Many(vec![p; count as usize]),
        };
        let variety = |scale: f64| {
            f64::from(region.tables.temperatures.variety.at(f64::from(p.x) / scale, f64::from(p.z) / scale))
        };
        match self {
            Self::Count(count) => repeat(count.get(random)),
            Self::NoiseThreshold { level, below, above } => {
                repeat(if variety(200.0) < *level { *below } else { *above })
            }
            Self::NoiseCount { ratio, factor, offset } => {
                repeat(((variety(*factor) + offset) * f64::from(*ratio)).ceil() as i32)
            }
            Self::Biome(biomes) => keep(biomes.contains(region.biome(p))),
            Self::Square => {
                let x = p.x + random.below(16);
                Places::One(BlockPos::new(x, p.y, p.z + random.below(16)))
            }
            Self::Filter(test) => keep(test.holds(region, p)),
            Self::Surface(map) => match region.height(*map, p.x, p.z) {
                y if y > region.dim().min_y() => Places::One(BlockPos::new(p.x, y, p.z)),
                _ => Places::None,
            },
            Self::Offset([x, y, z]) => {
                let [x, y, z] = [x, y, z].map(|axis| axis.get(random));
                Places::One(p.offset(x, y, z))
            }
            Self::Height(height) => Places::One(BlockPos::new(p.x, height.get(random), p.z)),
            Self::Chance(chance) => keep(random.f32() < *chance),
            Self::WaterDepth(max) => keep(region.height(SURFACE, p.x, p.z) - region.height(FLOOR, p.x, p.z) <= *max),
            Self::Scan { face, target, through, steps } => {
                let mut p = p;
                if !through.holds(region, p) {
                    return Places::None;
                }
                for _ in 0..*steps {
                    if target.holds(region, p) {
                        return Places::One(p);
                    }
                    p = p.step(*face);
                    if !region.dim().holds(p.y) {
                        return Places::None;
                    }
                    if !through.holds(region, p) {
                        break;
                    }
                }
                if target.holds(region, p) { Places::One(p) } else { Places::None }
            }
            Self::NearSurface { map, min, max } => {
                let depth = i64::from(p.y) - i64::from(region.height(*map, p.x, p.z));
                keep((i64::from(*min)..=i64::from(*max)).contains(&depth))
            }
            Self::Layers(count) => {
                let mut places = Vec::new();
                for layer in 0.. {
                    let before = places.len();
                    // The game rolls the count anew before every step.
                    let mut i = 0;
                    while i < count.get(random) {
                        let x = p.x + random.below(16);
                        let z = p.z + random.below(16);
                        let top = region.height(MOTION, x, z);
                        places.extend(floor_below(region, BlockPos::new(x, top, z), layer));
                        i += 1;
                    }
                    if places.len() == before {
                        break;
                    }
                }
                Places::Many(places)
            }
            Self::OneOf(parts) => random.pick(parts).apply(region, random, p),
            Self::Fixed(places) => {
                let here = |near: &&BlockPos| near.x >> 4 == p.x >> 4 && near.z >> 4 == p.z >> 4;
                Places::Many(places.iter().filter(here).copied().collect())
            }
            Self::Cuboid { width, height, edges, interior } => {
                let height = height.get(random);
                let (width, length) = (width.get(random), width.get(random));
                let mut places = Vec::new();
                for (x, y, z) in cuboid(width, height, length) {
                    let outer = [x == 0 || x == width, y == 0 || y == height, z == 0 || z == length];
                    let count = outer.iter().filter(|o| **o).count();
                    if (*edges || count < 2) && (*interior || count > 0) {
                        places.push(p.offset(x, y, z));
                    }
                }
                Places::Many(places)
            }
        }
    }
}

/// The free place above the floor of the given number, counted from `p` downwards.
fn floor_below(region: &Region<'_>, p: BlockPos, layer: i32) -> Option<BlockPos> {
    let tables = region.tables;
    let free = |state: u16| tables.data.is_air(state) || tables.is_liquid(state);
    let mut above = region.get(p);
    let mut passed = 0;
    for y in (region.dim().min_y()..p.y).rev() {
        let below = region.get(BlockPos::new(p.x, y, p.z));
        if !free(below) && free(above) && !tables.is(below, tables.blocks.bedrock) {
            if passed == layer {
                return Some(BlockPos::new(p.x, y + 1, p.z));
            }
            passed += 1;
        }
        above = below;
    }
    None
}

/// Positions of a cuboid, z runs fastest, then y, then x.
fn cuboid(width: i32, height: i32, length: i32) -> impl Iterator<Item = (i32, i32, i32)> {
    (0..=width).flat_map(move |x| (0..=height).flat_map(move |y| (0..=length).map(move |z| (x, y, z))))
}

/// A feature including the rules by which it is distributed.
pub struct Placed {
    #[cfg_attr(not(test), expect(dead_code, reason = "only for the comparison with the game"))]
    pub name: String,
    modifiers: Vec<Modifier>,
    feature: Arc<dyn Feature>,
}

impl Placed {
    /// `biomes` are the biomes to whose decoration the feature belongs.
    pub fn parse(library: &mut Library<'_>, name: &str, json: &Value, biomes: BiomeSet) -> Result<Self> {
        let modifiers = list(json, "placement")?.iter().map(|part| Modifier::parse(library, part, biomes));
        let modifiers = modifiers.collect::<Result<_>>().map_err(|e| format!("{name}: {e}"))?;
        Ok(Self { name: name.to_owned(), modifiers, feature: library.feature(field(json, "feature")?)? })
    }

    /// Places the feature starting at `p`. Returns whether anything was created.
    pub fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        self.advance(0, region, random, p)
    }

    fn advance(&self, from: usize, region: &mut Region<'_>, random: &mut Random, mut p: BlockPos) -> bool {
        for (i, modifier) in self.modifiers.iter().enumerate().skip(from) {
            match modifier.apply(region, random, p) {
                Places::One(next) => p = next,
                Places::None => return false,
                Places::Many(places) => {
                    return places.into_iter().fold(false, |any, p| self.advance(i + 1, region, random, p) | any);
                }
            }
        }
        self.feature.place(region, random, p)
    }
}

/// The decoration of all biomes, ordered by step.
pub struct Growth {
    pub steps: Vec<Vec<Placed>>,
    /// The numbers of the features per biome and step
    by_biome: Vec<Vec<Vec<u16>>>,
    possible: BiomeSet,
}

impl Growth {
    /// `possible` lists the biomes of the dimension in the order of their climate ranges.
    pub fn new<'a>(library: &mut Library<'a>, possible: &[u8]) -> Result<Self> {
        let entries = library.rules;
        let biomes = entries.get("biome").ok_or("worldgen/biome is missing")?;
        let placed = entries.get("placed_feature").ok_or("worldgen/placed_feature is missing")?;
        let biomes: Vec<&'a Value> = biomes.values().collect();
        let steps_of = |biome: u8| -> Result<Vec<Vec<&'a str>>> {
            list(biomes[usize::from(biome)], "features")?
                .iter()
                .map(|step| library.names("placed_feature", step))
                .collect()
        };
        let lists: Vec<(u8, Vec<Vec<&str>>)> =
            possible.iter().map(|biome| Ok((*biome, steps_of(*biome)?))).collect::<Result<_>>()?;

        let order = sorted(lists.iter().map(|(_, steps)| steps.as_slice()))?;
        let mut by_biome = vec![Vec::new(); biomes.len()];
        for (biome, steps) in &lists {
            let number = |step: usize, name: &&str| order[step].iter().position(|n| n == name).unwrap_or(0) as u16;
            let numbers = steps.iter().enumerate().map(|(step, names)| names.iter().map(|n| number(step, n)).collect());
            by_biome[usize::from(*biome)] = numbers.collect();
        }
        let mut set = BiomeSet::default();
        possible.iter().for_each(|biome| set.insert(*biome));
        let steps = order.iter().map(|names| {
            let parse = |name: &&str| {
                let mut home = BiomeSet::default();
                lists
                    .iter()
                    .filter(|(_, steps)| steps.iter().flatten().any(|n| n == name))
                    .for_each(|l| home.insert(l.0));
                let json = placed.get(*name).ok_or_else(|| format!("Unknown feature {name}"))?;
                Placed::parse(library, name, json, home)
            };
            names.iter().map(parse).collect::<Result<Vec<_>>>()
        });
        let steps = steps.collect::<Result<_>>()?;
        Ok(Self { steps, by_biome, possible: set })
    }

    /// Features of a step that occur in one of these biomes, in their order.
    pub fn of(&self, step: usize, present: &BiomeSet) -> BTreeSet<u16> {
        let biomes = present.iter().filter(|biome| self.possible.contains(*biome));
        biomes.filter_map(|biome| self.by_biome[usize::from(biome)].get(step)).flatten().copied().collect()
    }
}

/// One order per step that corresponds to the order in every single biome.
fn sorted<'a>(sources: impl Iterator<Item = &'a [Vec<&'a str>]>) -> Result<Vec<Vec<&'a str>>> {
    /// Step and number of the first occurrence
    type Key = (usize, usize);
    fn visit(
        edges: &BTreeMap<Key, BTreeSet<Key>>,
        key: Key,
        state: &mut BTreeMap<Key, bool>,
        out: &mut Vec<Key>,
    ) -> bool {
        match state.get(&key) {
            Some(done) => return *done,
            None => state.insert(key, false),
        };
        let fine = edges[&key].iter().all(|next| visit(edges, *next, state, out));
        state.insert(key, true);
        out.push(key);
        fine
    }

    let mut names: Vec<&str> = Vec::new();
    let mut edges: BTreeMap<Key, BTreeSet<Key>> = BTreeMap::new();
    let mut steps = 0;
    for source in sources {
        steps = steps.max(source.len());
        let mut keys = Vec::new();
        for (step, features) in source.iter().enumerate() {
            for name in features {
                let index = names.iter().position(|n| n == name).unwrap_or_else(|| {
                    names.push(name);
                    names.len() - 1
                });
                keys.push((step, index));
            }
        }
        for (i, key) in keys.iter().enumerate() {
            edges.entry(*key).or_default().extend(keys.get(i + 1));
        }
    }
    let (mut state, mut order) = (BTreeMap::new(), Vec::new());
    for key in edges.keys() {
        if !visit(&edges, *key, &mut state, &mut order) {
            return Err("The features of the biomes are in contradictory order".to_owned());
        }
    }
    let mut out = vec![Vec::new(); steps];
    order.iter().rev().for_each(|(step, index)| out[*step].push(names[*index]));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::sorted;

    #[test]
    fn order_respects_every_biome() {
        let first = [vec!["a", "b"], vec!["x"]];
        let second = [vec!["c", "b"], vec!["y", "x"]];
        let order = sorted([first.as_slice(), second.as_slice()].into_iter()).unwrap();
        assert_eq!(order, [vec!["c", "a", "b"], vec!["y", "x"]]);
        let clash = [vec!["b", "a"], vec![]];
        assert!(sorted([first.as_slice(), clash.as_slice()].into_iter()).is_err());
    }
}
