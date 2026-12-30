//! World generator of RustCraft.
//!
//! Overworld, Nether and End are created in [`crate::worldgen`] by the rules of the game, equal seeds result in
//! equal worlds there. Flat worlds consist only of layers.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rc_data::GameData;
use rc_protocol::BlockPos;

use crate::chunk::{Chunk, ChunkPos, HEIGHT, MIN_Y, Section};
use crate::dim::Dim;
use crate::palette::{BiomeStorage, VOLUME};
use crate::worldgen::{Field, World};

/// Topmost water layer
pub const SEA: i32 = 62;

pub enum Generator {
    Terrain(Box<Field>),
    Flat { layers: Vec<u16>, biome: u8, dim: Dim },
}

impl Generator {
    pub fn terrain(data: &'static GameData, seed: i64, structures: bool) -> Result<Self, String> {
        Ok(Self::Terrain(Box::new(Field::new(World::new(data, Dim::Overworld, seed, structures)?))))
    }

    pub fn nether(data: &'static GameData, seed: i64, structures: bool) -> Result<Self, String> {
        Ok(Self::Terrain(Box::new(Field::new(World::new(data, Dim::Nether, seed, structures)?))))
    }

    pub fn end(data: &'static GameData, seed: i64, structures: bool) -> Result<Self, String> {
        Ok(Self::Terrain(Box::new(Field::new(World::new(data, Dim::End, seed, structures)?))))
    }

    /// Layers for a dimension of their own
    pub fn flat_in(data: &GameData, layers: &str, home: Dim) -> Result<Self, String> {
        let mut made = Self::flat(data, layers)?;
        if let Self::Flat { dim, .. } = &mut made {
            *dim = home;
        }
        Ok(made)
    }

    /// `layers` from bottom to top, optionally followed by the biome, such as
    /// `bedrock,2*dirt,grass_block;plains`. Empty = void.
    pub fn flat(data: &GameData, layers: &str) -> Result<Self, String> {
        let mut parts = layers.split(';').map(str::trim);
        let (layers, biome) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let mut states = Vec::new();
        for part in layers.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (count, name) = match part.split_once('*') {
                Some((n, name)) => {
                    (n.trim().parse().map_err(|_| format!("Layer thickness in `{part}` is not a number"))?, name)
                }
                None => (1usize, part),
            };
            let state = data.parse_state(name.trim()).ok_or_else(|| format!("Unknown block `{name}`"))?;
            if states.len() + count > HEIGHT as usize {
                return Err("The layers are higher than the world".into());
            }
            states.extend(std::iter::repeat_n(state, count));
        }
        let biome = match biome {
            "" if states.is_empty() => "the_void",
            "" => "plains",
            name => rc_data::short(name),
        };
        let id = data.registry_id("minecraft:worldgen/biome", &format!("minecraft:{biome}"));
        let biome = id.ok_or_else(|| format!("Unknown biome `{biome}`"))? as u8;
        Ok(Self::Flat { layers: states, biome, dim: Dim::Overworld })
    }

    pub fn generate(&self, data: &GameData, pos: ChunkPos) -> Chunk {
        match self {
            Self::Terrain(terrain) => terrain.chunk(pos),
            Self::Flat { layers, biome, dim } => {
                let base = (dim.min_y() - MIN_Y) as usize;
                // Equal sections share their memory, above all the air.
                let mut air = None;
                let sections = std::array::from_fn(|i| {
                    let empty = (i + 1) * 16 <= base || i * 16 >= base + layers.len();
                    if let Some(air) = air.as_ref().filter(|_| empty) {
                        return Arc::clone(air);
                    }
                    let mut states = [0u16; VOLUME];
                    for (y, layer) in states.as_chunks_mut::<256>().0.iter_mut().enumerate() {
                        let layer_at = (i * 16 + y).checked_sub(base).and_then(|at| layers.get(at));
                        layer.fill(layer_at.copied().unwrap_or(0));
                    }
                    let section = Arc::new(Section::from_states(data, &states, BiomeStorage::Single(*biome)));
                    if empty {
                        air = Some(section.clone());
                    }
                    section
                });
                let mut chunk = Chunk::new(pos, sections).within(*dim);
                chunk.rebuild_heights(data);
                chunk
            }
        }
    }

    /// Cleans up when no chunk has been needed for a while. Once per second.
    pub fn rest(&self) {
        if let Self::Terrain(terrain) = self {
            terrain.rest();
        }
    }

    /// Position of a nearby structure of one of these kinds, at least `gap` chunks away. Can take
    /// seconds and ends early with `stop`.
    pub fn seek(&self, goals: &[String], from: BlockPos, gap: i32, stop: &AtomicBool) -> Option<BlockPos> {
        let Self::Terrain(terrain) = self else { return None };
        terrain.world.structures.as_ref()?.seek(&terrain.world, goals, from, gap, stop)
    }

    /// Biome at sea level without generating anything.
    pub fn biome(&self, x: i32, z: i32) -> u8 {
        match self {
            Self::Terrain(terrain) => terrain.world.biome_near(BlockPos::new(x, 63, z)),
            Self::Flat { biome, .. } => *biome,
        }
    }

    /// Suitable spawn point near the origin.
    pub fn find_spawn(&self) -> BlockPos {
        match self {
            Self::Terrain(terrain) => terrain.find_spawn(),
            Self::Flat { layers, .. } if layers.is_empty() => BlockPos::new(0, 64, 0),
            Self::Flat { layers, .. } => BlockPos::new(0, MIN_Y + layers.len() as i32, 0),
        }
    }
}
