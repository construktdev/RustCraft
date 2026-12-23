//! Erzeugt Welten, die bei gleichem Seed denen des Spiels entsprechen.
//!
//! Die Vorschriften, also Dichtefunktionen, Oberflaechenregeln und Merkmale, liegen als
//! Daten in der lokalen Spielinstallation. Dieser Teil wertet sie aus. Weil schon ein
//! anders gerundetes Bit einen Block verschieben kann, folgt die Reihenfolge der
//! Rechenschritte und Zufallszuege genau dem Vorbild.

mod aquifer;
mod carver;
mod cells;
mod climate;
mod decorator;
mod density;
mod dripstone;
mod feature;
mod field;
mod foliage;
mod ice;
mod multiface;
mod noise;
mod placement;
mod plant;
mod predicate;
mod proto;
mod random;
#[cfg(test)]
mod reference;
mod region;
mod shape;
mod stone;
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
use density::{Compiler, Function};
pub use field::Field;
pub use random::{Random, is_slime_chunk, population_seed};
pub use tables::Tables;
pub use terrain::Overworld;
use values::field;

pub(crate) use crate::chunk::{HEIGHT, MAX_Y, MIN_Y};

/// Erste Hoehe ueber dem Meer
pub const SEA_LEVEL: i32 = 63;
/// Darunter fuellt Lava alle Hohlraeume.
const LAVA_LEVEL: i32 = -54;

/// Die Dichtefunktionen der Oberwelt.
struct Router {
    density: Function,
    /// Vorlaeufige Oberflaeche, grob fuer das Grundwasser und fein fuer den Belag
    surface: Function,
    chunk_surface: Function,
    /// Temperatur, Feuchte, Festland, Abtragung, Tiefe, Eigenart
    climate: [Function; 6],
    barrier: Function,
    floodedness: Function,
    spread: Function,
    lava: Function,
    exclusion: Function,
}

impl Router {
    fn new(compiler: &mut Compiler<'_>, settings: &Value) -> Result<Self, String> {
        let router = field(settings, "noise_router")?;
        let aquifers = field(settings, "aquifers")?;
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
            surface: get(aquifers, "surface_level")?,
            barrier: get(aquifers, "barrier")?,
            floodedness: get(aquifers, "fluid_level_floodedness")?,
            spread: get(aquifers, "fluid_level_spread")?,
            lava: get(aquifers, "lava")?,
            exclusion: get(aquifers, "exclusion")?,
        })
    }
}

/// Liest einen Blockzustand: nur ein Name oder `{id, properties}`.
fn block_state(data: &GameData, json: &Value) -> Result<u16, String> {
    let name = json.as_str().or_else(|| json["id"].as_str()).or_else(|| json["Name"].as_str());
    let name = name.ok_or_else(|| format!("Blockzustand erwartet: {json}"))?;
    let state = data.parse_state(name).ok_or_else(|| format!("Unbekannter Block {name}"))?;
    let props = json.get("properties").or_else(|| json.get("Properties")).and_then(Value::as_object);
    Ok(props.into_iter().flatten().fold(state, |state, (key, value)| match value {
        Value::String(text) => data.with(state, key, text),
        other => data.with(state, key, &other.to_string()),
    }))
}

/// Liest eine Auswahl von Biomen: Name, Tag mit `#` oder Liste davon.
fn biome_set(data: &GameData, json: &Value) -> Result<BiomeSet, String> {
    const REGISTRY: &str = "minecraft:worldgen/biome";
    let mut set = BiomeSet::default();
    let single = std::slice::from_ref(json);
    for entry in json.as_array().map_or(single, Vec::as_slice) {
        let name = entry.as_str().ok_or_else(|| format!("Biom erwartet: {entry}"))?;
        match name.strip_prefix('#') {
            Some(tag) => data.tag(REGISTRY, tag).iter().for_each(|id| set.insert(*id as u8)),
            None => {
                let id = data.registry_id(REGISTRY, name).ok_or_else(|| format!("Unbekanntes Biom {name}"))?;
                set.insert(id as u8);
            }
        }
    }
    Ok(set)
}
