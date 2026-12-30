//! Conditions on a position and the choice of the block that goes there.

use rc_data::{BlockSet, GameData, state_flags};
use rc_protocol::BlockPos;
use serde_json::Value;

use super::block_state;
use super::noise::Layers;
use super::random::Random;
use super::region::Region;
use super::shape::{ALL, AXES, FACES, axis, face_of};
use super::values::{Ints, Weighted, anchor, field, float, int, kind, list, text};
use crate::dim::Dim;

type Result<T> = std::result::Result<T, String>;
type Shift = [i32; 3];

fn shift(json: &Value, key: &str) -> Shift {
    let part = |i: usize| json[key][i].as_i64().map_or(0, |v| v as i32);
    [part(0), part(1), part(2)]
}

const fn moved(p: BlockPos, shift: Shift) -> BlockPos {
    p.offset(shift[0], shift[1], shift[2])
}

/// Reads a selection of blocks: name, `#tag` or a list of them.
pub fn block_set(data: &GameData, json: &Value) -> Result<BlockSet> {
    let mut set = BlockSet::default();
    for id in block_list(data, json)? {
        set.insert(id);
    }
    Ok(set)
}

/// Like [`block_set`], but keeps the order.
pub fn block_list(data: &GameData, json: &Value) -> Result<Vec<u16>> {
    let single = std::slice::from_ref(json);
    let mut out = Vec::new();
    for entry in json.as_array().map_or(single, Vec::as_slice) {
        let name = entry.as_str().ok_or_else(|| format!("Block expected: {entry}"))?;
        match name.strip_prefix('#') {
            Some(tag) => out.extend(data.tag("minecraft:block", tag).iter().map(|id| *id as u16)),
            None => out.push(data.block_id(name).ok_or_else(|| format!("Unknown block {name}"))?),
        }
    }
    Ok(out)
}

/// One bit per state: still and flowing water, still and flowing lava, nothing.
fn fluid_set(data: &GameData, json: &Value) -> Result<u8> {
    let bit = |name: &str| match rc_data::short(name) {
        "water" => Ok(1),
        "flowing_water" => Ok(2),
        "lava" => Ok(4),
        "flowing_lava" => Ok(8),
        "empty" => Ok(16),
        other => Err(format!("Unknown fluid {other}")),
    };
    let single = std::slice::from_ref(json);
    json.as_array().map_or(single, Vec::as_slice).iter().try_fold(0, |set, entry| {
        let name = entry.as_str().ok_or_else(|| format!("Fluid expected: {entry}"))?;
        let Some(tag) = name.strip_prefix('#') else { return Ok(set | bit(name)?) };
        data.tag("minecraft:fluid", tag)
            .iter()
            .try_fold(set, |set, id| Ok(set | bit(data.registry_name("minecraft:fluid", *id).unwrap_or_default())?))
    })
}

#[derive(Debug)]
pub enum Test {
    Always,
    Blocks(BlockSet, Shift),
    Fluids(u8, Shift),
    All(Vec<Test>),
    Any(Vec<Test>),
    Not(Box<Test>),
    Survives(u16, Shift),
    Solid(Shift),
    Sturdy(usize, Shift),
    Replaceable(Shift),
    Inside(Shift),
    Volume {
        min: Shift,
        max: Shift,
        test: Box<Test>,
    },
    /// Lowest and highest block per dimension
    Heights([[i32; 2]; Dim::ALL.len()]),
}

impl Test {
    pub fn parse(data: &GameData, json: &Value) -> Result<Self> {
        let at = shift(json, "offset");
        let parts = || list(json, "predicates")?.iter().map(|part| Self::parse(data, part)).collect::<Result<Vec<_>>>();
        Ok(match kind(json)? {
            "true" => Self::Always,
            "matching_blocks" => Self::Blocks(block_set(data, field(json, "blocks")?)?, at),
            "matching_block_tag" => {
                Self::Blocks(data.block_set(rc_data::short(text(json, "tag")?.trim_start_matches('#'))), at)
            }
            "matching_fluids" => Self::Fluids(fluid_set(data, field(json, "fluids")?)?, at),
            "all_of" => Self::All(parts()?),
            "any_of" => Self::Any(parts()?),
            "not" => Self::Not(Box::new(Self::parse(data, field(json, "predicate")?)?)),
            "would_survive" => Self::Survives(block_state(data, field(json, "state")?)?, at),
            "solid" => Self::Solid(at),
            "has_sturdy_face" => {
                let face = text(json, "direction")?;
                Self::Sturdy(face_of(face).ok_or_else(|| format!("Unknown direction {face}"))?, at)
            }
            "replaceable" => Self::Replaceable(at),
            "inside_world_bounds" => Self::Inside(at),
            "volume_match" => Self::Volume {
                min: shift(json, "min"),
                max: shift(json, "max"),
                test: Box::new(Self::parse(data, field(json, "match").or_else(|_| field(json, "predicate"))?)?),
            },
            "height_range" => {
                let limits = |dim| -> Result<[i32; 2]> {
                    let [min, max] = ["min_inclusive", "max_inclusive"].map(|key| anchor(field(json, key)?, dim));
                    Ok([min?, max?])
                };
                Self::Heights([limits(Dim::Overworld)?, limits(Dim::Nether)?, limits(Dim::End)?])
            }
            other => return Err(format!("Unknown condition {other}")),
        })
    }

    /// Condition under a key that may be missing.
    pub fn optional(data: &GameData, json: &Value, key: &str) -> Result<Self> {
        json.get(key).map_or(Ok(Self::Always), |json| Self::parse(data, json))
    }

    pub fn holds(&self, region: &Region<'_>, p: BlockPos) -> bool {
        let data = region.tables.data;
        match self {
            Self::Always => true,
            Self::Blocks(set, by) => set.contains(region.tables.block(region.get(moved(p, *by)))),
            Self::Fluids(set, by) => {
                let state = region.get(moved(p, *by));
                let flowing = u8::from(!data.has(state, state_flags::FLUID_SOURCE));
                let bit = match data.fluid[usize::from(state)] {
                    1 => flowing,
                    2 => 2 + flowing,
                    _ => 4,
                };
                set >> bit & 1 != 0
            }
            Self::All(parts) => parts.iter().all(|part| part.holds(region, p)),
            Self::Any(parts) => parts.iter().any(|part| part.holds(region, p)),
            Self::Not(part) => !part.holds(region, p),
            Self::Survives(state, by) => region.survives(*state, moved(p, *by)),
            Self::Solid(by) => region.has(moved(p, *by), state_flags::SOLID),
            Self::Sturdy(face, by) => region.is_sturdy(moved(p, *by), *face),
            Self::Replaceable(by) => region.has(moved(p, *by), state_flags::REPLACEABLE),
            Self::Inside(by) => region.dim().holds(p.y + by[1]),
            Self::Volume { min, max, test } => (min[0]..=max[0])
                .all(|x| (min[2]..=max[2]).all(|z| (min[1]..=max[1]).all(|y| test.holds(region, p.offset(x, y, z))))),
            Self::Heights(limits) => {
                let [min, max] = limits[region.dim() as usize];
                (min..=max).contains(&p.y)
            }
        }
    }
}

/// Noise that selects states by position.
#[derive(Debug)]
pub struct Pattern {
    noise: Layers,
    scale: f32,
}

impl Pattern {
    fn parse(json: &Value, noise: &str, scale: &str) -> Result<Self> {
        let seed = field(json, "seed")?.as_i64().ok_or("seed is not a number")?;
        Ok(Self { noise: Layers::parse(field(json, noise)?, &mut Random::linear(seed))?, scale: float(json, scale)? })
    }

    fn at(&self, p: BlockPos) -> f32 {
        let scale = f64::from(self.scale);
        self.noise.at(f64::from(p.x) * scale, f64::from(p.y) * scale, f64::from(p.z) * scale)
    }

    /// Like [`Self::at`], but scaled with single precision.
    fn at_coarse(&self, p: BlockPos) -> f32 {
        let [x, y, z] = [p.x, p.y, p.z].map(|v| f64::from(v as f32 * self.scale));
        self.noise.at(x, y, z)
    }
}

fn by_noise(states: &[u16], value: f32) -> u16 {
    let place = ((1.0 + value) / 2.0).clamp(0.0, 0.9999);
    states[(place * states.len() as f32) as usize]
}

/// Determines which block goes to a position.
#[derive(Debug)]
pub enum Provider {
    State(u16),
    Weighted(Weighted<u16>),
    /// The first rule that applies counts.
    Rules(Vec<(Test, Provider)>, Option<Box<Provider>>),
    Rotated(Box<Provider>, Option<usize>),
    Count(Box<Provider>, String, Ints),
    Random(Vec<u16>),
    /// Keeps the properties of the previous block.
    Keep(Box<Provider>),
    Noise(Pattern, Vec<u16>),
    Dual {
        variety: [i32; 2],
        slow: Pattern,
        fine: Pattern,
        states: Vec<u16>,
    },
    Threshold {
        noise: Pattern,
        threshold: f32,
        chance: f32,
        default: u16,
        low: Vec<u16>,
        high: Vec<u16>,
    },
}

impl Provider {
    pub fn parse(data: &GameData, json: &Value) -> Result<Self> {
        if let Some(name) = json.as_str() {
            return Self::parse(data, &data.worldgen.rule("block_state_provider", name)?);
        }
        if json.get("type").is_none() {
            return block_state(data, json).map(Self::State);
        }
        let states = |key: &str| list(json, key)?.iter().map(|s| block_state(data, s)).collect::<Result<Vec<_>>>();
        let inner = |key: &str| Self::parse(data, field(json, key)?).map(Box::new);
        Ok(match kind(json)? {
            "simple" => Self::State(block_state(data, field(json, "state")?)?),
            "weighted" => Self::Weighted(Weighted::parse(list(json, "entries")?, |s| block_state(data, s))?),
            "rule_based" => {
                let rules = list(json, "rules")?.iter().map(|rule| {
                    Ok((Test::parse(data, field(rule, "if_true")?)?, Self::parse(data, field(rule, "then")?)?))
                });
                let fallback = json.get("fallback").map(|f| Self::parse(data, f).map(Box::new)).transpose()?;
                Self::Rules(rules.collect::<Result<_>>()?, fallback)
            }
            "rotated" => {
                let side = json["direction"].as_str().map(|f| face_of(f).ok_or("Unknown direction")).transpose()?;
                Self::Rotated(inner("state")?, side)
            }
            "randomized_int" => {
                let values = Ints::parse(field(json, "values")?)?;
                Self::Count(inner("source")?, text(json, "property")?.to_owned(), values)
            }
            "random_block" => {
                let ids = block_list(data, field(json, "blocks")?)?;
                Self::Random(ids.iter().map(|id| data.blocks[usize::from(*id)].default_state).collect())
            }
            "copy_properties" => Self::Keep(inner("source")?),
            "noise" => Self::Noise(Pattern::parse(json, "noise", "scale")?, states("states")?),
            "dual_noise" => {
                let variety = &json["variety"];
                let bound =
                    |key: &str, i: usize| variety[i].as_i64().map_or_else(|| int(variety, key), |v| Ok(v as i32));
                Self::Dual {
                    variety: [bound("min_inclusive", 0)?, bound("max_inclusive", 1)?],
                    slow: Pattern::parse(json, "slow_noise", "slow_scale")?,
                    fine: Pattern::parse(json, "noise", "scale")?,
                    states: states("states")?,
                }
            }
            "noise_threshold" => Self::Threshold {
                noise: Pattern::parse(json, "noise", "scale")?,
                threshold: float(json, "threshold")?,
                chance: float(json, "high_chance")?,
                default: block_state(data, field(json, "default_state")?)?,
                low: states("low_states")?,
                high: states("high_states")?,
            },
            other => return Err(format!("Unknown state provider {other}")),
        })
    }

    /// The state for this position. If no rule applies, the previous block stays.
    pub fn state(&self, region: &Region<'_>, random: &mut Random, p: BlockPos) -> u16 {
        self.choice(region, random, p).unwrap_or_else(|| region.get(p))
    }

    /// The state for this position, or nothing if no rule applies.
    pub fn choice(&self, region: &Region<'_>, random: &mut Random, p: BlockPos) -> Option<u16> {
        let data = region.tables.data;
        Some(match self {
            Self::State(state) => *state,
            Self::Weighted(list) => *list.pick(random)?,
            Self::Rules(rules, fallback) => {
                let matched = rules
                    .iter()
                    .filter(|rule| rule.0.holds(region, p))
                    .find_map(|rule| rule.1.choice(region, random, p));
                return matched.or_else(|| fallback.as_ref()?.choice(region, random, p));
            }
            Self::Rotated(source, side) => {
                let side = side.unwrap_or_else(|| *random.pick(&ALL));
                let state = data.with(source.state(region, random, p), "axis", AXES[axis(side)]);
                data.with(state, "facing", FACES[side])
            }
            Self::Count(source, property, values) => {
                let state = source.state(region, random, p);
                if !data.block(state).has(property) {
                    return Some(state);
                }
                data.with(state, property, &values.get(random).to_string())
            }
            Self::Random(states) if states.is_empty() => return None,
            Self::Random(states) => *random.pick(states),
            Self::Keep(source) => data.copy_props(region.get(p), source.state(region, random, p)),
            Self::Noise(noise, states) => by_noise(states, noise.at(p)),
            Self::Dual { variety, slow, fine, states } => {
                let part = (f64::from(slow.at_coarse(p)) + 1.0) / 2.0;
                let (min, max) = (f64::from(variety[0]), f64::from(variety[1] + 1));
                let count = (min + part.clamp(0.0, 1.0) * (max - min)) as i32;
                let few: Vec<u16> = (0..count)
                    .map(|i| {
                        by_noise(states, slow.at_coarse(p.offset(i.wrapping_mul(54_545), 0, i.wrapping_mul(34_234))))
                    })
                    .collect();
                by_noise(&few, fine.at(p))
            }
            Self::Threshold { noise, threshold, chance, default, low, high } => {
                if noise.at(p) < *threshold {
                    *random.pick(low)
                } else if random.f32() < *chance {
                    *random.pick(high)
                } else {
                    *default
                }
            }
        })
    }
}
