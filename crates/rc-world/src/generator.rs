//! Weltgenerator von RustCraft.
//!
//! Die Oberwelt entsteht in [`crate::worldgen`] nach den Vorschriften des Spiels, gleiche
//! Startwerte ergeben dort gleiche Welten. Flachwelten bestehen nur aus Schichten.

use std::sync::Arc;

use rc_data::GameData;
use rc_protocol::BlockPos;

use crate::chunk::{Chunk, ChunkPos, HEIGHT, MIN_Y, SECTIONS, Section};
use crate::palette::{BiomeStorage, VOLUME};
use crate::worldgen::{Field, Overworld};

/// Oberste Wasserschicht
pub const SEA: i32 = 62;

pub enum Generator {
    Terrain(Box<Field>),
    Flat { layers: Vec<u16>, biome: u8 },
}

impl Generator {
    pub fn terrain(data: &'static GameData, seed: i64) -> Result<Self, String> {
        Ok(Self::Terrain(Box::new(Field::new(Overworld::new(data, seed)?))))
    }

    /// `layers` von unten nach oben und dahinter auf Wunsch das Biom, etwa
    /// `bedrock,2*dirt,grass_block;plains`. Leer = Leere.
    pub fn flat(data: &GameData, layers: &str) -> Result<Self, String> {
        let mut parts = layers.split(';').map(str::trim);
        let (layers, biome) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let mut states = Vec::new();
        for part in layers.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (count, name) = match part.split_once('*') {
                Some((n, name)) => {
                    (n.trim().parse().map_err(|_| format!("Schichtdicke in `{part}` ist keine Zahl"))?, name)
                }
                None => (1usize, part),
            };
            let state = data.parse_state(name.trim()).ok_or_else(|| format!("Unbekannter Block `{name}`"))?;
            if states.len() + count > HEIGHT as usize {
                return Err("Die Schichten sind hoeher als die Welt".into());
            }
            states.extend(std::iter::repeat_n(state, count));
        }
        let biome = match biome {
            "" if states.is_empty() => "the_void",
            "" => "plains",
            name => rc_data::short(name),
        };
        let id = data.registry_id("minecraft:worldgen/biome", &format!("minecraft:{biome}"));
        let biome = id.ok_or_else(|| format!("Unbekanntes Biom `{biome}`"))? as u8;
        Ok(Self::Flat { layers: states, biome })
    }

    pub fn generate(&self, data: &GameData, pos: ChunkPos) -> Chunk {
        match self {
            Self::Terrain(terrain) => terrain.chunk(pos),
            Self::Flat { layers, biome } => {
                let sections = std::array::from_fn(|i| {
                    let mut states = [0u16; VOLUME];
                    for (y, layer) in states.as_chunks_mut::<256>().0.iter_mut().enumerate() {
                        layer.fill(layers.get(i * 16 + y).copied().unwrap_or(0));
                    }
                    Arc::new(Section::from_states(data, &states, BiomeStorage::Single(*biome)))
                });
                let mut chunk = Chunk::new(pos, sections);
                chunk.rebuild_heights(data);
                chunk
            }
        }
    }

    /// Raeumt auf, wenn laenger kein Chunk gebraucht wurde. Einmal je Sekunde.
    pub fn rest(&self) {
        if let Self::Terrain(terrain) = self {
            terrain.rest();
        }
    }

    /// Geeigneter Einstiegspunkt nahe dem Ursprung.
    pub fn find_spawn(&self) -> BlockPos {
        match self {
            Self::Terrain(terrain) => terrain.find_spawn(),
            Self::Flat { layers, .. } if layers.is_empty() => BlockPos::new(0, 64, 0),
            Self::Flat { layers, .. } => BlockPos::new(0, MIN_Y + layers.len() as i32, 0),
        }
    }
}
