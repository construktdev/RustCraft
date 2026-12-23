//! Chunks: blocks, biomes, light and height maps of a 16x16 column.
//!
//! Sections and light arrays are reference-counted individually. Background jobs such as saving or
//! encoding receive a cheap copy of the whole chunk and read it without locks while the game loop
//! keeps working. Copying only happens on a change, and only for the affected section.

use std::sync::Arc;

use bytes::BufMut;
use rc_data::{GameData, state_flags};
use rc_protocol::{BlockPos, Compound, Nbt, Write};
use rustc_hash::FxHashMap;

use crate::item::{ItemStack, items_from_nbt, items_to_nbt};
use crate::palette::{BiomeStorage, BlockStorage, VOLUME, pack_values};

pub const MIN_Y: i32 = -64;
pub const HEIGHT: i32 = 384;
pub const MAX_Y: i32 = MIN_Y + HEIGHT;
pub const SECTIONS: usize = (HEIGHT / 16) as usize;
/// Light is also kept for one section below and one above the world.
pub const LIGHT_SECTIONS: usize = SECTIONS + 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChunkPos {
    pub x: i32,
    pub z: i32,
}

impl ChunkPos {
    #[inline]
    pub const fn new(x: i32, z: i32) -> Self {
        Self { x, z }
    }

    #[inline]
    pub const fn of(pos: BlockPos) -> Self {
        Self { x: pos.x >> 4, z: pos.z >> 4 }
    }

    pub fn at(x: f64, z: f64) -> Self {
        Self { x: x.floor() as i32 >> 4, z: z.floor() as i32 >> 4 }
    }

    /// Distance in chunks, diagonals count once.
    #[inline]
    pub fn distance(self, other: Self) -> i32 {
        (self.x - other.x).abs().max((self.z - other.z).abs())
    }

    #[inline]
    pub const fn offset(self, dx: i32, dz: i32) -> Self {
        Self { x: self.x + dx, z: self.z + dz }
    }
}

/// Cell index within a section, x runs fastest.
#[inline]
pub const fn index(x: i32, y: i32, z: i32) -> usize {
    ((y & 15) << 8 | (z & 15) << 4 | x & 15) as usize
}

#[derive(Clone, Debug)]
pub struct Section {
    pub blocks: BlockStorage,
    pub biomes: BiomeStorage,
    /// Cells that are not air
    pub non_air: u16,
    pub fluids: u16,
    /// Cells that react to random ticks
    pub ticking: u16,
}

impl Section {
    pub fn empty(biomes: BiomeStorage) -> Self {
        Self { blocks: BlockStorage::Single(0), biomes, non_air: 0, fluids: 0, ticking: 0 }
    }

    pub fn from_states(data: &GameData, states: &[u16; VOLUME], biomes: BiomeStorage) -> Self {
        let blocks = BlockStorage::from_states(states);
        let mut out = Self { blocks, biomes, non_air: 0, fluids: 0, ticking: 0 };
        if let BlockStorage::Single(state) = out.blocks {
            out.count(data, state, VOLUME as i32);
        } else {
            for state in states {
                out.count(data, *state, 1);
            }
        }
        out
    }

    #[inline]
    fn count(&mut self, data: &GameData, state: u16, n: i32) {
        let add = |field: &mut u16| *field = (i32::from(*field) + n) as u16;
        if !data.is_air(state) {
            add(&mut self.non_air);
        }
        if data.fluid[usize::from(state)] != 0 {
            add(&mut self.fluids);
        }
        if data.has(state, state_flags::RANDOM_TICK) {
            add(&mut self.ticking);
        }
    }

    pub fn set(&mut self, data: &GameData, index: usize, state: u16) -> u16 {
        let old = self.blocks.set(index, state);
        if old != state {
            self.count(data, old, -1);
            self.count(data, state, 1);
        }
        old
    }
}

/// Light of a section, four bits per cell.
#[derive(Clone, Debug, Default)]
pub enum LightSection {
    #[default]
    Dark,
    Full,
    Data(Arc<[u8; 2048]>),
}

impl LightSection {
    /// Chooses the compact representation for uniform arrays.
    pub fn from_array(data: Box<[u8; 2048]>) -> Self {
        match data[0] {
            0 if data.iter().all(|b| *b == 0) => Self::Dark,
            0xFF if data.iter().all(|b| *b == 0xFF) => Self::Full,
            _ => Self::Data(Arc::from(data)),
        }
    }

    #[inline]
    pub fn get(&self, index: usize) -> u8 {
        match self {
            Self::Dark => 0,
            Self::Full => 15,
            Self::Data(data) => data[index >> 1] >> ((index & 1) * 4) & 15,
        }
    }

    pub fn set(&mut self, index: usize, level: u8) {
        if self.get(index) == level {
            return;
        }
        let data = match self {
            Self::Data(data) => Arc::make_mut(data),
            uniform => {
                let fill = if matches!(uniform, Self::Full) { 0xFF } else { 0 };
                *uniform = Self::Data(Arc::new([fill; 2048]));
                let Self::Data(data) = uniform else { unreachable!() };
                Arc::make_mut(data)
            }
        };
        let shift = (index & 1) * 4;
        let byte = &mut data[index >> 1];
        *byte = *byte & !(15 << shift) | level << shift;
    }

    fn put(&self, out: &mut Vec<u8>) {
        out.varint(2048);
        match self {
            Self::Dark => out.put_bytes(0, 2048),
            Self::Full => out.put_bytes(0xFF, 2048),
            Self::Data(data) => out.put_slice(&data[..]),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Light {
    pub sky: [LightSection; LIGHT_SECTIONS],
    pub block: [LightSection; LIGHT_SECTIONS],
}

/// Heights as the distance to the world floor: 0 = column empty, otherwise topmost hit + 1.
#[derive(Clone, Debug)]
pub struct Heightmaps {
    pub surface: [u16; 256],
    pub motion: [u16; 256],
    pub motion_no_leaves: [u16; 256],
}

impl Default for Heightmaps {
    fn default() -> Self {
        Self { surface: [0; 256], motion: [0; 256], motion_no_leaves: [0; 256] }
    }
}

/// Additional data for individual blocks.
#[derive(Clone, Debug)]
pub enum BlockEntity {
    Container(Vec<ItemStack>),
    Furnace(Box<Furnace>),
    Brewing(Box<Brewing>),
    Sign(Box<Sign>),
    /// Unknown content, is saved and sent along unchanged.
    Other(Compound),
}

#[derive(Clone, Debug, Default)]
pub struct Furnace {
    /// Input, fuel, result
    pub items: [ItemStack; 3],
    pub burn_left: i32,
    pub burn_total: i32,
    pub progress: i32,
}

#[derive(Clone, Debug, Default)]
pub struct Brewing {
    /// Three bottles, ingredient, fuel
    pub items: [ItemStack; 5],
    /// Remaining and entire duration
    pub left: i32,
    pub total: i32,
    /// How many more times the fuel is enough, and for how many it was in the beginning
    pub fuel: i32,
    pub fuel_total: i32,
    /// Ingredient the process began with
    pub reagent: i32,
}

#[derive(Clone, Debug, Default)]
pub struct Sign {
    pub front: [String; 4],
    pub back: [String; 4],
}

impl Sign {
    fn side(lines: &[String; 4]) -> Compound {
        let messages: Vec<Nbt> = lines.iter().map(|l| Nbt::from(l.as_str())).collect();
        Compound::new().with("messages", messages).with("color", "black").with("has_glowing_text", false)
    }

    fn read_side(tag: Option<&Compound>) -> [String; 4] {
        let messages = tag.and_then(|t| t.list("messages")).unwrap_or_default();
        std::array::from_fn(|i| match messages.get(i) {
            Some(Nbt::String(line)) => line.clone(),
            Some(Nbt::Compound(c)) => c.string("text").unwrap_or_default().to_owned(),
            _ => String::new(),
        })
    }
}

impl BlockEntity {
    /// Data for the client. The contents of containers are none of its business until they are
    /// opened.
    pub fn client_nbt(&self) -> Compound {
        match self {
            Self::Container(_) | Self::Furnace(_) | Self::Brewing(_) => Compound::new(),
            Self::Sign(sign) => Compound::new()
                .with("front_text", Sign::side(&sign.front))
                .with("back_text", Sign::side(&sign.back))
                .with("is_waxed", false),
            Self::Other(tag) => tag.clone(),
        }
    }

    pub fn to_nbt(&self) -> Compound {
        match self {
            Self::Container(items) => Compound::new().with("Items", items_to_nbt(items)),
            Self::Furnace(f) => Compound::new()
                .with("Items", items_to_nbt(&f.items))
                .with("lit_time_remaining", f.burn_left as i16)
                .with("lit_total_time", f.burn_total as i16)
                .with("cooking_time_spent", f.progress as i16),
            Self::Brewing(b) => Compound::new()
                .with("Items", items_to_nbt(&b.items))
                .with("BrewTime", b.left)
                .with("total_brew_time", b.total)
                .with("Fuel", b.fuel)
                .with("total_fuel", b.fuel_total),
            Self::Sign(_) => self.client_nbt(),
            Self::Other(tag) => tag.clone(),
        }
    }

    /// `name` is the block name without a namespace.
    pub fn from_nbt(name: &str, tag: Compound) -> Self {
        let items = |size| items_from_nbt(tag.list("Items").unwrap_or_default(), size);
        if let Some(size) = container_size(name) {
            return Self::Container(items(size));
        }
        if is_furnace(name) {
            let mut slots = items(3).into_iter();
            let mut next = || slots.next().unwrap_or_default();
            let int = |key| tag.int(key).unwrap_or(0) as i32;
            return Self::Furnace(Box::new(Furnace {
                items: [next(), next(), next()],
                burn_left: int("lit_time_remaining"),
                burn_total: int("lit_total_time"),
                progress: int("cooking_time_spent"),
            }));
        }
        if name == "brewing_stand" {
            let mut slots = items(5).into_iter();
            let items: [ItemStack; 5] = std::array::from_fn(|_| slots.next().unwrap_or_default());
            let int = |key| tag.int(key).unwrap_or(0) as i32;
            return Self::Brewing(Box::new(Brewing {
                left: int("BrewTime"),
                total: int("total_brew_time"),
                fuel: int("Fuel"),
                fuel_total: int("total_fuel"),
                reagent: items[3].id,
                items,
            }));
        }
        if name.ends_with("sign") {
            return Self::Sign(Box::new(Sign {
                front: Sign::read_side(tag.compound("front_text")),
                back: Sign::read_side(tag.compound("back_text")),
            }));
        }
        Self::Other(tag)
    }

    /// Initial content of a freshly placed block.
    pub fn fresh(name: &str) -> Self {
        Self::from_nbt(name, Compound::new())
    }

    /// All contained items, for example to drop them when mined.
    pub fn take_items(&mut self) -> Vec<ItemStack> {
        let items = match self {
            Self::Container(items) => std::mem::take(items),
            Self::Furnace(f) => std::mem::take(&mut f.items).into(),
            Self::Brewing(b) => std::mem::take(&mut b.items).into(),
            // The book on a lectern
            Self::Other(tag) => tag.compound("Book").map(ItemStack::from_nbt).into_iter().collect(),
            Self::Sign(_) => Vec::new(),
        };
        items.into_iter().filter(|i| !i.is_empty()).collect()
    }
}

/// Number of slots of the simple containers.
pub fn container_size(name: &str) -> Option<usize> {
    match name {
        "chest" | "trapped_chest" | "barrel" | "ender_chest" => Some(27),
        "hopper" => Some(5),
        "dispenser" | "dropper" => Some(9),
        _ if name.ends_with("shulker_box") || name.ends_with("copper_chest") => Some(27),
        _ => None,
    }
}

pub fn is_furnace(name: &str) -> bool {
    matches!(name, "furnace" | "blast_furnace" | "smoker")
}

/// Key in [`Chunk::extra`] for entities
pub const LOOSE: &str = "rustcraft_entities";
/// Key in [`Chunk::extra`] for areas in which a structure determines new creatures
pub const ZONES: &str = "rustcraft_zones";

#[derive(Clone, Debug)]
pub struct Chunk {
    pub pos: ChunkPos,
    pub sections: [Arc<Section>; SECTIONS],
    pub light: Light,
    pub lit: bool,
    pub heights: Box<Heightmaps>,
    /// Key: see [`Chunk::entity_key`]
    pub block_entities: FxHashMap<u32, BlockEntity>,
    /// Information from other servers that should be preserved when saving.
    pub extra: Option<Arc<Compound>>,
}

impl Chunk {
    pub fn new(pos: ChunkPos, sections: [Arc<Section>; SECTIONS]) -> Self {
        Self {
            pos,
            sections,
            light: Light::default(),
            lit: false,
            heights: Box::default(),
            block_entities: FxHashMap::default(),
            extra: None,
        }
    }

    pub fn empty(pos: ChunkPos, biome: u8) -> Self {
        let section = Arc::new(Section::empty(BiomeStorage::Single(biome)));
        Self::new(pos, std::array::from_fn(|_| section.clone()))
    }

    /// Key of a block within the chunk.
    #[inline]
    pub const fn entity_key(pos: BlockPos) -> u32 {
        ((pos.y - MIN_Y) as u32) << 8 | ((pos.z & 15) << 4 | pos.x & 15) as u32
    }

    pub const fn entity_pos(&self, key: u32) -> BlockPos {
        BlockPos::new(
            self.pos.x << 4 | (key & 15) as i32,
            (key >> 8) as i32 + MIN_Y,
            self.pos.z << 4 | (key >> 4 & 15) as i32,
        )
    }

    /// State at world coordinates, air outside the build height.
    #[inline]
    pub fn get(&self, x: i32, y: i32, z: i32) -> u16 {
        let section = (y - MIN_Y) >> 4;
        match self.sections.get(section as usize) {
            Some(s) => s.blocks.get(index(x, y, z)),
            None => 0,
        }
    }

    pub fn biome(&self, x: i32, y: i32, z: i32) -> u8 {
        let section = ((y - MIN_Y) >> 4).clamp(0, SECTIONS as i32 - 1);
        self.sections[section as usize].biomes.get(((y >> 2 & 3) << 4 | (z >> 2 & 3) << 2 | x >> 2 & 3) as usize)
    }

    /// Sets a block and keeps counters and height maps current. Not the light.
    pub fn set(&mut self, data: &GameData, x: i32, y: i32, z: i32, state: u16) -> u16 {
        let Some(section) = self.sections.get_mut(((y - MIN_Y) >> 4) as usize) else { return 0 };
        if section.blocks.get(index(x, y, z)) == state {
            return state;
        }
        let old = Arc::make_mut(section).set(data, index(x, y, z), state);
        self.update_heights(data, x, y, z, state);
        old
    }

    fn update_heights(&mut self, data: &GameData, x: i32, y: i32, z: i32, state: u16) {
        let column = ((z & 15) << 4 | x & 15) as usize;
        let height = (y - MIN_Y + 1) as u16;
        let tests: [fn(&GameData, u16) -> bool; 3] = [is_surface, is_motion, is_motion_no_leaves];
        for (i, test) in tests.into_iter().enumerate() {
            let map = self.heights.map(i);
            if test(data, state) {
                map[column] = map[column].max(height);
            } else if map[column] == height {
                let below = self.scan_down(data, x, y - 1, z, test);
                self.heights.map(i)[column] = below;
            }
        }
    }

    fn scan_down(&self, data: &GameData, x: i32, from: i32, z: i32, test: fn(&GameData, u16) -> bool) -> u16 {
        let mut y = from;
        while y >= MIN_Y {
            let section = &self.sections[((y - MIN_Y) >> 4) as usize];
            if section.non_air == 0 {
                y = (y & !15) - 1;
                continue;
            }
            if test(data, section.blocks.get(index(x, y, z))) {
                return (y - MIN_Y + 1) as u16;
            }
            y -= 1;
        }
        0
    }

    /// Recalculates all height maps, for example after loading.
    pub fn rebuild_heights(&mut self, data: &GameData) {
        *self.heights = Heightmaps::default();
        let Some(top) = self.sections.iter().rposition(|s| s.non_air > 0) else { return };
        let mut states = [0u16; VOLUME];
        let mut open = 256 * 3;
        for section in (0..=top).rev() {
            if self.sections[section].non_air == 0 {
                continue;
            }
            self.sections[section].blocks.unpack(&mut states);
            for layer in (0..16).rev() {
                let height = (section * 16 + layer + 1) as u16;
                for column in 0..256 {
                    let state = states[layer << 8 | column];
                    if state == 0 {
                        continue;
                    }
                    let hits = [is_surface(data, state), is_motion(data, state), is_motion_no_leaves(data, state)];
                    for (i, hit) in hits.into_iter().enumerate() {
                        let slot = &mut self.heights.map(i)[column];
                        if hit && *slot == 0 {
                            *slot = height;
                            open -= 1;
                        }
                    }
                }
                if open == 0 {
                    return;
                }
            }
        }
    }

    /// World coordinate y directly above the topmost motion-blocking block.
    pub fn top_y(&self, x: i32, z: i32) -> i32 {
        i32::from(self.heights.motion[((z & 15) << 4 | x & 15) as usize]) + MIN_Y
    }

    #[inline]
    pub fn sky_light(&self, x: i32, y: i32, z: i32) -> u8 {
        let section = ((y - MIN_Y) >> 4) + 1;
        match self.light.sky.get(section as usize) {
            Some(s) => s.get(index(x, y, z)),
            None if section < 0 => 0,
            None => 15,
        }
    }

    #[inline]
    pub fn block_light(&self, x: i32, y: i32, z: i32) -> u8 {
        self.light.block.get((((y - MIN_Y) >> 4) + 1) as usize).map_or(0, |s| s.get(index(x, y, z)))
    }

    /// Approximate memory use in bytes.
    pub fn memory(&self) -> usize {
        let blocks: usize = self.sections.iter().map(|s| s.blocks.heap_size() + size_of::<Section>()).sum();
        let light = self.light.sky.iter().chain(&self.light.block);
        let light = light.filter(|l| matches!(l, LightSection::Data(_))).count() * 2064;
        size_of::<Self>() + size_of::<Heightmaps>() + blocks + light
    }
}

impl Heightmaps {
    fn map(&mut self, index: usize) -> &mut [u16; 256] {
        match index {
            0 => &mut self.surface,
            1 => &mut self.motion,
            _ => &mut self.motion_no_leaves,
        }
    }
}

#[inline]
fn is_surface(data: &GameData, state: u16) -> bool {
    !data.is_air(state)
}

#[inline]
fn is_motion(data: &GameData, state: u16) -> bool {
    data.has(state, state_flags::MOTION_BLOCKING)
}

#[inline]
fn is_motion_no_leaves(data: &GameData, state: u16) -> bool {
    data.has(state, state_flags::MOTION_BLOCKING_NO_LEAVES)
}

/// Hides valuable blocks that are enclosed on all sides. The client receives ordinary stone instead
/// and cannot find them with manipulated textures.
#[derive(Clone, Debug)]
pub struct AntiXray {
    hidden: Vec<bool>,
    stone: u16,
    deepslate: u16,
}

impl AntiXray {
    pub fn new(data: &GameData, blocks: impl IntoIterator<Item = u16>) -> Self {
        let mut hidden = vec![false; data.block_of.len()];
        for block in blocks {
            let b = &data.blocks[usize::from(block)];
            hidden[usize::from(b.first_state)..usize::from(b.first_state + b.state_count)].fill(true);
        }
        Self { hidden, stone: data.known.stone, deepslate: data.known.deepslate }
    }

    #[inline]
    pub fn hides(&self, state: u16) -> bool {
        self.hidden[usize::from(state)]
    }
}

/// The four neighbors in the order -x, +x, -z, +z.
pub type Neighbors<'a> = [Option<&'a Chunk>; 4];

/// Writes the complete chunk packet including light.
pub fn encode_chunk(
    data: &GameData,
    chunk: &Chunk,
    neighbors: Neighbors<'_>,
    xray: Option<&AntiXray>,
    biome_count: usize,
    out: &mut Vec<u8>,
) {
    out.varint(data.packets.play_out.level_chunk_with_light);
    out.put_i32(chunk.pos.x);
    out.put_i32(chunk.pos.z);

    // IDs: 1 = surface, 4 = motion blocking, 5 = the same without leaves
    out.varint(3);
    for (kind, map) in [(1, &chunk.heights.surface), (4, &chunk.heights.motion), (5, &chunk.heights.motion_no_leaves)] {
        out.varint(kind);
        let packed = pack_values(&map.map(u64::from), 9);
        out.varint(packed.len() as i32);
        packed.iter().for_each(|w| out.put_u64(*w));
    }

    let mut body = Vec::with_capacity(32 * 1024);
    for (i, section) in chunk.sections.iter().enumerate() {
        body.put_u16(section.non_air);
        body.put_u16(section.fluids);
        match xray.filter(|x| section.blocks.may_contain(|s| x.hides(s))) {
            Some(xray) => {
                obfuscate(data, chunk, i, neighbors, xray).encode(data.direct_bits, &mut body);
            }
            None => section.blocks.encode(data.direct_bits, &mut body),
        }
        section.biomes.encode(biome_count, &mut body);
    }
    out.byte_array(&body);

    let visible: Vec<(BlockPos, i32, &BlockEntity)> = chunk
        .block_entities
        .iter()
        .filter_map(|(key, entity)| {
            let pos = chunk.entity_pos(*key);
            let kind = data.block(chunk.get(pos.x, pos.y, pos.z)).block_entity;
            (kind >= 0).then_some((pos, kind, entity))
        })
        .collect();
    out.varint(visible.len() as i32);
    for (pos, kind, entity) in visible {
        out.put_u8(((pos.x & 15) << 4 | pos.z & 15) as u8);
        out.put_i16(pos.y as i16);
        out.varint(kind);
        Nbt::Compound(entity.client_nbt()).write_network(out);
    }

    encode_light(chunk, out);
}

/// Light data in the form shared by the chunk and light packets. Sections far above the terrain are
/// omitted, the client assumes full sky light there.
pub fn encode_light(chunk: &Chunk, out: &mut Vec<u8>) {
    let top = chunk.sections.iter().rposition(|s| s.non_air > 0).map_or(0, |i| i + 2);
    let mut masks = [0u64; 4];
    for i in 0..LIGHT_SECTIONS {
        let bit = 1u64 << i;
        match &chunk.light.sky[i] {
            LightSection::Dark => masks[2] |= bit,
            LightSection::Full if i > top => {}
            _ => masks[0] |= bit,
        }
        match &chunk.light.block[i] {
            LightSection::Dark if i > top => {}
            LightSection::Dark => masks[3] |= bit,
            _ => masks[1] |= bit,
        }
    }
    masks.iter().for_each(|m| out.bitset(*m));
    for (mask, sections) in [(masks[0], &chunk.light.sky), (masks[1], &chunk.light.block)] {
        out.varint(mask.count_ones() as i32);
        sections.iter().enumerate().filter(|(i, _)| mask >> i & 1 != 0).for_each(|(_, s)| s.put(out));
    }
}

fn obfuscate(
    data: &GameData,
    chunk: &Chunk,
    section: usize,
    neighbors: Neighbors<'_>,
    xray: &AntiXray,
) -> BlockStorage {
    let mut states = [0u16; VOLUME];
    chunk.sections[section].blocks.unpack(&mut states);
    let original = states;
    let base_y = MIN_Y + section as i32 * 16;
    let opaque = |state: u16| data.has(state, state_flags::FULL_OPAQUE);
    let beside = |neighbor: usize, x: i32, y: i32, z: i32| {
        // Unknown neighbor: better to hide.
        neighbors[neighbor].is_none_or(|c| opaque(c.get(x, y, z)))
    };
    let replacement = if base_y < 0 { xray.deepslate } else { xray.stone };
    for (i, state) in states.iter_mut().enumerate() {
        if !xray.hides(*state) {
            continue;
        }
        let (x, y, z) = ((i & 15) as i32, base_y + (i >> 8) as i32, (i >> 4 & 15) as i32);
        let enclosed = (if x > 0 { opaque(original[i - 1]) } else { beside(0, 15, y, z) })
            && (if x < 15 { opaque(original[i + 1]) } else { beside(1, 0, y, z) })
            && (if z > 0 { opaque(original[i - 16]) } else { beside(2, x, y, 15) })
            && (if z < 15 { opaque(original[i + 16]) } else { beside(3, x, y, 0) })
            && (if i >= 256 { opaque(original[i - 256]) } else { opaque(chunk.get(x, y - 1, z)) })
            && (if i < VOLUME - 256 { opaque(original[i + 256]) } else { opaque(chunk.get(x, y + 1, z)) });
        if enclosed {
            *state = replacement;
        }
    }
    BlockStorage::from_states(&states)
}
