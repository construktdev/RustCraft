//! Generates worlds that match the game's for the same seed.
//!
//! The rules, meaning density functions, surface rules and features, are stored as data in the
//! local game installation. This part evaluates them. Because even one bit rounded differently can
//! move a block, the order of the computation steps and random draws follows the original exactly.

mod aquifer;
mod carver;
mod cells;
mod city;
mod climate;
mod decorator;
mod density;
mod dripstone;
mod end;
mod feature;
mod field;
mod foliage;
mod fortress;
mod frame;
mod ice;
mod jigsaw;
mod mansion;
mod mine;
mod monument;
mod multiface;
mod nether;
mod noise;
mod placement;
mod plant;
mod predicate;
mod proto;
mod random;
#[cfg(test)]
mod reference;
mod region;
mod relic;
mod shape;
mod stone;
mod stronghold;
mod structure;
mod surface;
mod tables;
mod template;
mod terrain;
mod tree;
mod trunk;
mod turn;
mod values;

use rc_data::GameData;
use serde_json::Value;

use climate::BiomeSet;
pub use climate::Temperatures;
use density::{Compiler, Function};
pub use end::{Pillar, gateway, gateway_order, island};
pub use field::Field;
pub use random::{Random, is_slime_chunk, population_seed};
pub use tables::Tables;
pub use terrain::World;
use values::field;

pub(crate) use crate::chunk::{HEIGHT, MAX_Y, MIN_Y};

/// First height above the sea
pub const SEA_LEVEL: i32 = 63;
/// Below this, lava fills all cavities.
const LAVA_LEVEL: i32 = -54;

/// The density functions of a dimension.
struct Router {
    density: Function,
    /// Preliminary surface for the covering
    chunk_surface: Function,
    /// Temperature, humidity, continentalness, erosion, depth, weirdness
    climate: [Function; 6],
    /// Missing if there is no groundwater but only a sea.
    ground: Option<Ground>,
}

/// What determines the groundwater
struct Ground {
    /// Preliminary surface, coarse
    surface: Function,
    barrier: Function,
    floodedness: Function,
    spread: Function,
    lava: Function,
    exclusion: Function,
}

impl Router {
    fn new(compiler: &mut Compiler<'_>, settings: &Value) -> Result<Self, String> {
        let router = field(settings, "noise_router")?;
        let mut get = |json: &Value, key: &str| compiler.compile(field(json, key)?);
        Ok(Self {
            climate: [
                get(router, "temperature")?,
                get(router, "vegetation")?,
                get(router, "continents")?,
                get(router, "erosion")?,
                get(router, "depth")?,
                get(router, "ridges")?,
            ],
            density: get(router, "final_density")?,
            chunk_surface: get(router, "chunk_surface_level")?,
            ground: match settings.get("aquifers") {
                None => None,
                Some(rules) => Some(Ground {
                    surface: get(rules, "surface_level")?,
                    barrier: get(rules, "barrier")?,
                    floodedness: get(rules, "fluid_level_floodedness")?,
                    spread: get(rules, "fluid_level_spread")?,
                    lava: get(rules, "lava")?,
                    exclusion: get(rules, "exclusion")?,
                }),
            },
        })
    }
}

/// Reads a block state: just a name or `{id, properties}`.
fn block_state(data: &GameData, json: &Value) -> Result<u16, String> {
    let name = json.as_str().or_else(|| json["id"].as_str()).or_else(|| json["Name"].as_str());
    let name = name.ok_or_else(|| format!("Block state expected: {json}"))?;
    let state = data.parse_state(name).ok_or_else(|| format!("Unknown block {name}"))?;
    let props = json.get("properties").or_else(|| json.get("Properties")).and_then(Value::as_object);
    Ok(props.into_iter().flatten().fold(state, |state, (key, value)| match value {
        Value::String(text) => data.with(state, key, text),
        other => data.with(state, key, &other.to_string()),
    }))
}

/// Reads a selection of biomes: name, tag with `#` or a list of them.
fn biome_set(data: &GameData, json: &Value) -> Result<BiomeSet, String> {
    const REGISTRY: &str = "minecraft:worldgen/biome";
    let mut set = BiomeSet::default();
    let single = std::slice::from_ref(json);
    for entry in json.as_array().map_or(single, Vec::as_slice) {
        let name = entry.as_str().ok_or_else(|| format!("Biome expected: {entry}"))?;
        match name.strip_prefix('#') {
            Some(tag) => data.tag(REGISTRY, tag).iter().for_each(|id| set.insert(*id as u8)),
            None => {
                let id = data.registry_id(REGISTRY, name).ok_or_else(|| format!("Unknown biome {name}"))?;
                set.insert(id as u8);
            }
        }
    }
    Ok(set)
}
