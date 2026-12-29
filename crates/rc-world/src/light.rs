//! Sky and block light.
//!
//! [`light_chunk`] computes the light of a chunk as a pure function of its 3x3 neighborhood and
//! therefore runs without locks on background threads. [`update`] then applies individual block
//! changes. Light reaches at most 15 cells, so both methods get by with the direct neighbors.

use std::cell::RefCell;
use std::sync::Arc;

use rc_data::GameData;
use rc_protocol::BlockPos;

use crate::chunk::{Chunk, ChunkPos, HEIGHT, LIGHT_SECTIONS, Light, LightSection, MIN_Y, SECTIONS};
use crate::palette::VOLUME;

const WIDTH: usize = 48;
const LAYER: usize = WIDTH * WIDTH;
const CELLS: usize = LAYER * HEIGHT as usize;
const MAX: u8 = 15;

/// Nine chunks, row by row from northwest to southeast. The center has index 4.
pub type Area<'a> = [&'a Chunk; 9];

/// Horizontal distance of every column to the middle chunk. Light that can no longer reach it is
/// not followed in the first place.
static DISTANCE: [u8; LAYER] = {
    let mut table = [0u8; LAYER];
    let mut i = 0;
    while i < LAYER {
        let (x, z) = (i % WIDTH, i / WIDTH);
        let dx = if x < 16 { 16 - x } else { x.saturating_sub(31) };
        let dz = if z < 16 { 16 - z } else { z.saturating_sub(31) };
        table[i] = (dx + dz) as u8;
        i += 1;
    }
    table
};

struct Scratch {
    levels: Box<[u8]>,
    /// Open cells per light level. Bright before dark means that almost every cell receives its
    /// final value immediately.
    buckets: [Vec<u32>; 16],
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch {
        levels: Box::default(),
        buckets: Default::default(),
    });
}

/// Frees the working memory of this thread until light is needed again.
pub fn rest() {
    SCRATCH.with_borrow_mut(|scratch| {
        scratch.levels = Box::default();
        scratch.buckets = Default::default();
    });
}

#[inline]
fn state_at(area: &Area<'_>, cell: usize) -> u16 {
    let y = cell / LAYER;
    let column = cell % LAYER;
    let (x, z) = (column % WIDTH, column / WIDTH);
    area[(z >> 4) * 3 + (x >> 4)].sections[y >> 4].blocks.get((y & 15) << 8 | (z & 15) << 4 | x & 15)
}

struct Spread<'a> {
    data: &'a GameData,
    area: Area<'a>,
    levels: &'a mut [u8],
    buckets: &'a mut [Vec<u32>; 16],
}

impl Spread<'_> {
    /// Lights a cell from a neighbor of level `from`.
    #[inline]
    fn offer(&mut self, cell: usize, from: u8) {
        let limit = self.levels[cell].max(DISTANCE[cell % LAYER]);
        if from <= limit + 1 {
            return;
        }
        let dampening = self.data.dampening[usize::from(state_at(&self.area, cell))].max(1);
        let level = from.saturating_sub(dampening);
        if level > limit {
            self.levels[cell] = level;
            self.buckets[usize::from(level)].push(cell as u32);
        }
    }

    fn run(&mut self) {
        for level in (2..=MAX).rev() {
            let mut open = std::mem::take(&mut self.buckets[usize::from(level)]);
            for cell in open.drain(..) {
                let cell = cell as usize;
                if self.levels[cell] != level {
                    continue;
                }
                // The edge of the 48-wide grid is 16 away and is never reached.
                self.offer(cell - 1, level);
                self.offer(cell + 1, level);
                self.offer(cell - WIDTH, level);
                self.offer(cell + WIDTH, level);
                if cell >= LAYER {
                    self.offer(cell - LAYER, level);
                }
                if cell + LAYER < CELLS {
                    self.offer(cell + LAYER, level);
                }
            }
            self.buckets[usize::from(level)] = open;
        }
        self.buckets[0].clear();
        self.buckets[1].clear();
    }
}

/// Computes the light of the middle chunk. Height maps must be current.
pub fn light_chunk(data: &GameData, area: Area<'_>) -> Light {
    SCRATCH.with_borrow_mut(|scratch| {
        if scratch.levels.is_empty() {
            scratch.levels = vec![0; CELLS].into_boxed_slice();
        }
        Light { sky: sky(data, area, scratch), block: block(data, area, scratch) }
    })
}

fn sky(data: &GameData, area: Area<'_>, scratch: &mut Scratch) -> [LightSection; LIGHT_SECTIONS] {
    if !area[4].dim.has_sky() {
        return Default::default();
    }
    // From this height upwards there is unobstructed daylight in a column.
    let mut open = [0u16; LAYER];
    for (column, height) in open.iter_mut().enumerate() {
        let (x, z) = (column % WIDTH, column / WIDTH);
        let mut y = usize::from(area[(z >> 4) * 3 + (x >> 4)].heights.surface[(z & 15) << 4 | x & 15]);
        while y > 0 && data.dampening[usize::from(state_at(&area, (y - 1) * LAYER + column))] == 0 {
            y -= 1;
        }
        *height = y as u16;
    }

    scratch.levels.fill(0);
    // Cells with daylight count as done, otherwise they would be visited again.
    for (column, height) in open.iter().enumerate() {
        if DISTANCE[column] <= MAX {
            for neighbor in [column - 1, column + 1, column - WIDTH, column + WIDTH] {
                for y in usize::from(*height)..usize::from(open[neighbor]) {
                    scratch.levels[y * LAYER + column] = MAX;
                }
            }
        }
    }
    let mut spread = Spread { data, area, levels: &mut scratch.levels, buckets: &mut scratch.buckets };
    for (column, height) in open.iter().enumerate() {
        if DISTANCE[column] >= MAX {
            continue;
        }
        let height = usize::from(*height);
        if height > 0 {
            spread.offer((height - 1) * LAYER + column, MAX);
        }
        for neighbor in [column - 1, column + 1, column - WIDTH, column + WIDTH] {
            for y in height..usize::from(open[neighbor]) {
                spread.offer(y * LAYER + neighbor, MAX);
            }
        }
    }
    spread.run();

    let highest = (0..256).map(|i| open[(i / 16 + 16) * WIDTH + i % 16 + 16]).max().unwrap_or(0);
    std::array::from_fn(|i| match i {
        0 => LightSection::Dark,
        _ if i > SECTIONS || (i - 1) * 16 >= usize::from(highest) => LightSection::Full,
        _ => extract(&scratch.levels, i - 1, |y, column| y >= usize::from(open[column])),
    })
}

fn block(data: &GameData, area: Area<'_>, scratch: &mut Scratch) -> [LightSection; LIGHT_SECTIONS] {
    let mut cleared = false;
    for (n, chunk) in area.iter().enumerate() {
        let corner = n / 3 * 16 * WIDTH + n % 3 * 16;
        for (s, section) in chunk.sections.iter().enumerate() {
            if section.non_air == 0 || !section.blocks.may_contain(|s| data.emission[usize::from(s)] > 0) {
                continue;
            }
            if !cleared {
                scratch.levels.fill(0);
                cleared = true;
            }
            let mut states = [0u16; VOLUME];
            section.blocks.unpack(&mut states);
            for (i, state) in states.iter().enumerate() {
                let emission = data.emission[usize::from(*state)];
                let column = corner + (i >> 4 & 15) * WIDTH + (i & 15);
                if emission > DISTANCE[column] {
                    let cell = (s * 16 + (i >> 8)) * LAYER + column;
                    scratch.levels[cell] = emission;
                    scratch.buckets[usize::from(emission)].push(cell as u32);
                }
            }
        }
    }
    if !cleared {
        return Default::default();
    }
    Spread { data, area, levels: &mut scratch.levels, buckets: &mut scratch.buckets }.run();
    std::array::from_fn(|i| match i {
        1..=SECTIONS => extract(&scratch.levels, i - 1, |_, _| false),
        _ => LightSection::Dark,
    })
}

fn extract(levels: &[u8], section: usize, daylight: impl Fn(usize, usize) -> bool) -> LightSection {
    let mut out = Box::new([0u8; 2048]);
    for (i, byte) in out.iter_mut().enumerate() {
        let y = section * 16 + (i >> 7);
        let column = ((i >> 3 & 15) + 16) * WIDTH + (i & 7) * 2 + 16;
        let level = |column: usize| {
            if daylight(y, column) { MAX } else { levels[y * LAYER + column] }
        };
        *byte = level(column) | level(column + 1) << 4;
    }
    LightSection::from_array(out)
}

/// Mutable 3x3 neighborhood around a chunk of the running world.
pub struct Region<'a> {
    pub center: ChunkPos,
    /// Like [`Area`], missing chunks stay untouched.
    pub chunks: [Option<&'a mut Arc<Chunk>>; 9],
    /// Bit per chunk whose light has changed
    pub touched: u16,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Sky,
    Block,
}

impl Region<'_> {
    fn cell(&self, pos: BlockPos) -> usize {
        let x = pos.x - (self.center.x - 1) * 16;
        let z = pos.z - (self.center.z - 1) * 16;
        (pos.y - MIN_Y) as usize * LAYER + z as usize * WIDTH + x as usize
    }

    #[inline]
    fn chunk(&self, cell: usize) -> Option<&Chunk> {
        let column = cell % LAYER;
        self.chunks[((column / WIDTH) >> 4) * 3 + ((column % WIDTH) >> 4)].as_deref().map(|c| &**c)
    }

    #[inline]
    fn index(cell: usize) -> usize {
        let column = cell % LAYER;
        ((cell / LAYER) & 15) << 8 | ((column / WIDTH) & 15) << 4 | (column % WIDTH) & 15
    }

    #[inline]
    fn state(&self, cell: usize) -> u16 {
        self.chunk(cell).map_or(0, |c| c.sections[(cell / LAYER) >> 4].blocks.get(Self::index(cell)))
    }

    #[inline]
    fn level(&self, kind: Kind, cell: usize) -> u8 {
        self.chunk(cell).map_or(0, |c| {
            let section = ((cell / LAYER) >> 4) + 1;
            match kind {
                Kind::Sky => c.light.sky[section].get(Self::index(cell)),
                Kind::Block => c.light.block[section].get(Self::index(cell)),
            }
        })
    }

    fn set_level(&mut self, kind: Kind, cell: usize, level: u8) {
        let column = cell % LAYER;
        let slot = ((column / WIDTH) >> 4) * 3 + ((column % WIDTH) >> 4);
        if let Some(chunk) = &mut self.chunks[slot] {
            self.touched |= 1 << slot;
            let section = ((cell / LAYER) >> 4) + 1;
            let light = &mut Arc::make_mut(chunk).light;
            let sections = if kind == Kind::Sky { &mut light.sky } else { &mut light.block };
            sections[section].set(Self::index(cell), level);
        }
    }
}

/// Neighbors of a cell with a marker for the downward direction.
#[inline]
fn neighbors(cell: usize) -> impl Iterator<Item = (usize, bool)> {
    let column = cell % LAYER;
    let (x, z) = (column % WIDTH, column / WIDTH);
    [
        (cell >= LAYER, cell.wrapping_sub(LAYER), true),
        (cell + LAYER < CELLS, cell + LAYER, false),
        (x > 0, cell.wrapping_sub(1), false),
        (x < WIDTH - 1, cell + 1, false),
        (z > 0, cell.wrapping_sub(WIDTH), false),
        (z < WIDTH - 1, cell + WIDTH, false),
    ]
    .into_iter()
    .filter_map(|(inside, cell, down)| inside.then_some((cell, down)))
}

/// Updates the light after block changes in the middle chunk. All changes of a chunk should be in
/// one call, then every cell is only touched once.
pub fn update(data: &GameData, region: &mut Region<'_>, changes: &[BlockPos]) {
    let sky = region.chunks[4].as_ref().is_none_or(|chunk| chunk.dim.has_sky());
    for kind in [Kind::Sky, Kind::Block].into_iter().filter(|kind| sky || *kind == Kind::Block) {
        update_kind(data, region, changes, kind);
    }
}

fn update_kind(data: &GameData, region: &mut Region<'_>, changes: &[BlockPos], kind: Kind) {
    let mut dim: Vec<(u32, u8)> = Vec::new();
    let mut bright: [Vec<u32>; 16] = Default::default();
    let emission = |region: &Region<'_>, cell: usize| match kind {
        Kind::Sky => 0,
        Kind::Block => data.emission[usize::from(region.state(cell))],
    };

    for pos in changes {
        if !(MIN_Y..MIN_Y + HEIGHT).contains(&pos.y) {
            continue;
        }
        let cell = region.cell(*pos);
        let old = region.level(kind, cell);
        let own = emission(region, cell);
        region.set_level(kind, cell, own);
        if own > 0 {
            bright[usize::from(own)].push(cell as u32);
        }
        // Necessary even at level 0: that is how bright neighbors report as sources.
        dim.push((cell as u32, old));
    }

    let mut next = 0;
    while let Some((cell, level)) = dim.get(next).copied() {
        next += 1;
        let cell = cell as usize;
        for (neighbor, down) in neighbors(cell) {
            let current = region.level(kind, neighbor);
            if current == 0 {
                continue;
            }
            let from_here = current < level || kind == Kind::Sky && down && level == MAX && current == MAX;
            if !from_here {
                bright[usize::from(current)].push(neighbor as u32);
                continue;
            }
            let own = emission(region, neighbor);
            region.set_level(kind, neighbor, own);
            if own > 0 {
                bright[usize::from(own)].push(neighbor as u32);
            }
            dim.push((neighbor as u32, current));
        }
        // Above the topmost layer lies the open sky.
        if kind == Kind::Sky && cell + LAYER >= CELLS && data.dampening[usize::from(region.state(cell))] == 0 {
            region.set_level(kind, cell, MAX);
            bright[usize::from(MAX)].push(cell as u32);
        }
    }

    for level in (1..=MAX).rev() {
        let mut open = std::mem::take(&mut bright[usize::from(level)]);
        while let Some(cell) = open.pop() {
            let cell = cell as usize;
            if region.level(kind, cell) != level {
                continue;
            }
            for (neighbor, down) in neighbors(cell) {
                let current = region.level(kind, neighbor);
                let falls = kind == Kind::Sky && down && level == MAX;
                if current >= level || !falls && current + 1 >= level {
                    continue;
                }
                let dampening = data.dampening[usize::from(region.state(neighbor))];
                let reached = if falls && dampening == 0 { MAX } else { level.saturating_sub(dampening.max(1)) };
                if reached > current && region.chunk(neighbor).is_some() {
                    region.set_level(kind, neighbor, reached);
                    if reached == level {
                        open.push(neighbor as u32);
                    } else {
                        bright[usize::from(reached)].push(neighbor as u32);
                    }
                }
            }
        }
    }
}
