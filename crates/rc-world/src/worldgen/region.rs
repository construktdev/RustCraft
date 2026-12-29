//! The window in which a chunk is decorated: itself and its eight neighbors.

use rc_protocol::{BlockPos, Compound, Nbt};

use super::climate::Zoom;
use super::proto::{FINAL, Guest, Proto, index};
use super::random::Random;
use super::{MIN_Y, Tables};
use crate::dim::Dim;

/// Heights at which a cavity ends at the top and bottom.
#[derive(Clone, Copy, Debug)]
pub struct Span {
    pub floor: Option<i32>,
    pub ceiling: Option<i32>,
}

pub struct Region<'a> {
    pub tables: &'a Tables,
    pub seed: i64,
    /// The middle chunk
    pub x: i32,
    pub z: i32,
    /// Row by row in z, within that in x
    chunks: [&'a mut Proto; 9],
    zoom: Zoom,
    /// A random source of its own besides that of the feature currently being placed
    pub random: Random,
    /// Recording for the comparison with the game: position, before, after
    #[cfg(test)]
    pub writes: Vec<(BlockPos, u16, u16)>,
}

impl<'a> Region<'a> {
    pub fn new(tables: &'a Tables, seed: i64, chunks: [&'a mut Proto; 9], zoom: Zoom, random: Random) -> Self {
        let (x, z) = (chunks[4].x, chunks[4].z);
        Self {
            tables,
            seed,
            x,
            z,
            chunks,
            zoom,
            random,
            #[cfg(test)]
            writes: Vec::new(),
        }
    }

    #[inline]
    pub const fn dim(&self) -> Dim {
        self.tables.dim
    }

    #[inline]
    const fn slot(&self, x: i32, z: i32) -> Option<usize> {
        let (dx, dz) = ((x >> 4) - self.x + 1, (z >> 4) - self.z + 1);
        if dx >= 0 && dx < 3 && dz >= 0 && dz < 3 { Some((dx + dz * 3) as usize) } else { None }
    }

    /// Outside the window everything is air.
    #[inline]
    pub fn get(&self, p: BlockPos) -> u16 {
        if !self.dim().holds(p.y) {
            return self.tables.blocks.void_air;
        }
        self.slot(p.x, p.z).map_or(self.tables.blocks.air, |i| self.chunks[i].get(p.x, p.y, p.z))
    }

    /// Sets a block. Outside the window nothing happens.
    pub fn set(&mut self, p: BlockPos, state: u16) -> bool {
        self.set_quietly(p, state) && {
            // Some blocks are only right once the surroundings are finished.
            match self.tables.shapes.revisits(state) {
                Some(0) => self.mark(p),
                Some(up) => self.mark(p.offset(0, up, 0)),
                None => {}
            }
            true
        }
    }

    /// Like [`Self::set`], but notes nothing for postprocessing.
    pub fn set_quietly(&mut self, p: BlockPos, state: u16) -> bool {
        let Some(slot) = self.slot(p.x, p.z) else { return false };
        #[cfg(test)]
        self.writes.push((p, self.get(p), state));
        if !self.dim().holds(p.y) {
            return true;
        }
        let chunk = &mut *self.chunks[slot];
        if !chunk.entities.is_empty() && self.tables.data.block(state).block_entity < 0 {
            chunk.entities.remove(&(index(p.x, p.y, p.z) as u32));
        }
        chunk.set(&self.tables.opaque, FINAL, p.x, p.y, p.z, state);
        true
    }

    /// First free height of a map.
    #[inline]
    pub fn height(&self, map: usize, x: i32, z: i32) -> i32 {
        self.slot(x, z).map_or(self.dim().min_y(), |i| self.chunks[i].height(map, x, z))
    }

    pub fn biome(&self, p: BlockPos) -> u8 {
        self.zoom.biome(p.x, p.y, p.z, |x, y, z| {
            let (dx, dz) = (((x >> 2) - self.x + 1).clamp(0, 2), ((z >> 2) - self.z + 1).clamp(0, 2));
            let y = (y - (MIN_Y >> 2)).clamp(0, 95);
            self.chunks[(dx + dz * 3) as usize].biomes[super::climate::cell(x & 3, y, z & 3)]
        })
    }

    /// Does the position lie in the window that may be changed?
    #[inline]
    pub const fn reaches(&self, p: BlockPos) -> bool {
        self.slot(p.x, p.z).is_some()
    }

    /// Searches from `p` upwards and downwards for the end of a cavity.
    pub fn scan(
        &self,
        p: BlockPos,
        range: i32,
        inside: &dyn Fn(u16) -> bool,
        edge: &dyn Fn(u16) -> bool,
    ) -> Option<Span> {
        if !inside(self.get(p)) {
            return None;
        }
        let end = |by: i32| {
            let mut at = p;
            for _ in 1..range {
                if !inside(self.get(at)) {
                    break;
                }
                at = at.offset(0, by, 0);
            }
            edge(self.get(at)).then_some(at.y)
        };
        Some(Span { ceiling: end(1), floor: end(-1) })
    }

    fn at(&mut self, p: BlockPos) -> Option<(&mut Proto, u32)> {
        let slot = self.slot(p.x, p.z).filter(|_| self.dim().holds(p.y))?;
        Some((&mut *self.chunks[slot], index(p.x, p.y, p.z) as u32))
    }

    /// The block is looked at again as soon as the chunk is finished.
    pub fn mark(&mut self, p: BlockPos) {
        if let Some((chunk, index)) = self.at(p) {
            chunk.marks.push(index);
        }
    }

    /// Notes up to two blocks above a changed one.
    pub fn mark_above(&mut self, p: BlockPos) {
        for up in 1..=2 {
            let above = p.offset(0, up, 0);
            if self.is_air(above) {
                break;
            }
            self.mark(above);
        }
    }

    /// The fluid here starts moving as soon as the chunk is finished.
    pub fn flow(&mut self, p: BlockPos) {
        if let Some((chunk, index)) = self.at(p) {
            chunk.flows.push(index);
        }
    }

    /// The block here checks its support as soon as the chunk is finished.
    pub fn wake(&mut self, p: BlockPos) {
        if let Some((chunk, index)) = self.at(p) {
            chunk.wakes.push(index);
        }
    }

    /// Stores content, such as that of a chest.
    pub fn furnish(&mut self, p: BlockPos, content: Compound) {
        if let Some((chunk, index)) = self.at(p) {
            chunk.entities.insert(index, content);
        }
    }

    /// Takes over the content of a block from a template. Containers receive new loot.
    pub fn furnish_block(&mut self, p: BlockPos, state: u16, content: &Compound, random: &mut Random) {
        const CONTAINERS: [&str; 9] = [
            "chest",
            "trapped_chest",
            "barrel",
            "dispenser",
            "dropper",
            "hopper",
            "shulker_box",
            "crafter",
            "decorated_pot",
        ];
        let data = self.tables.data;
        let kind = data.block(state).block_entity;
        let Some(name) = data.registry_name("minecraft:block_entity_type", kind) else { return };
        let mut content = content.clone();
        content.put("id", name);
        if CONTAINERS.contains(&rc_data::short(name)) {
            content.put("LootTableSeed", Nbt::Long(random.long()));
        }
        self.furnish(p, content);
    }

    /// Brings a creature from a template into the world.
    pub fn invite(&mut self, content: Compound, pos: [f64; 3]) {
        let cell = BlockPos::new(pos[0].floor() as i32, pos[1].floor() as i32, pos[2].floor() as i32);
        if let Some(slot) = self.slot(cell.x, cell.z) {
            self.chunks[slot].guests.push(Guest { content, pos });
        }
    }

    // --- Frequent questions about a position

    #[inline]
    pub fn is_air(&self, p: BlockPos) -> bool {
        self.tables.data.is_air(self.get(p))
    }

    #[inline]
    pub fn has(&self, p: BlockPos, flag: u16) -> bool {
        self.tables.data.has(self.get(p), flag)
    }

    /// Is this water, no matter whether source or flowing?
    #[inline]
    pub fn is_water(&self, p: BlockPos) -> bool {
        self.tables.data.fluid[usize::from(self.get(p))] == 1
    }

    /// Is there a water source here, also in a waterlogged block?
    #[inline]
    pub fn is_water_source(&self, p: BlockPos) -> bool {
        self.tables.is_water_source(self.get(p))
    }

    #[inline]
    pub fn is_empty_or_water(&self, p: BlockPos) -> bool {
        let state = self.get(p);
        self.tables.data.is_air(state) || self.tables.is(state, self.tables.blocks.water)
    }

    #[inline]
    pub fn is_sturdy(&self, p: BlockPos, face: usize) -> bool {
        self.tables.data.is_sturdy(self.get(p), face)
    }

    /// Does still water freeze at this position?
    pub fn freezes(&self, biome: u8, p: BlockPos) -> bool {
        let state = self.get(p);
        self.tables.is(state, self.tables.blocks.water)
            && self.tables.is_water_source(state)
            && self.tables.temperatures.is_cold(biome, p.x, p.y, p.z)
    }

    /// Does snow stay at this position?
    pub fn snows(&self, biome: u8, p: BlockPos) -> bool {
        let (state, snow) = (self.get(p), self.tables.blocks.snow);
        self.dim().holds(p.y)
            && (self.tables.data.is_air(state) || self.tables.is(state, snow))
            && self.tables.temperatures.snows(biome, p.x, p.y, p.z)
            && self.survives(snow, p)
    }
}
