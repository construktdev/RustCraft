//! Ein Chunk im Bau.

use std::ops::Range;
use std::sync::Arc;

use rc_data::{BlockSet, GameData, state_flags};
use rc_protocol::nbt::Compound;
use rustc_hash::FxHashMap;

use super::climate::Biomes;
use super::turn::{Flip, Turn};
use super::{HEIGHT, MAX_Y, MIN_Y};

/// Hoehenkarten: die beiden ersten halten den Stand vor dem Bewuchs fest.
pub const RAW_SURFACE: usize = 0;
pub const RAW_FLOOR: usize = 1;
pub const SURFACE: usize = 2;
pub const FLOOR: usize = 3;
pub const MOTION: usize = 4;
pub const NO_LEAVES: usize = 5;
pub const RAW: Range<usize> = 0..2;
pub const FINAL: Range<usize> = 2..6;

/// Welche Hoehenkarten ein Blockzustand abschliesst, ein Bit je Karte.
pub struct Opaque(Vec<u8>);

impl Opaque {
    pub fn new(data: &GameData) -> Self {
        let sets: [BlockSet; 2] =
            ["blocks_motion_in_heightmap", "blocks_motion_in_heightmap_no_leaves"].map(|name| data.block_set(name));
        let mask = |(state, flags): (usize, &u16)| {
            let block = data.block_of[state];
            let fluid = data.fluid[state] != 0;
            let any = flags & state_flags::AIR == 0;
            let solid = sets[0].contains(block);
            [any, solid, any, solid, solid || fluid, sets[1].contains(block) || fluid]
                .iter()
                .zip(0..)
                .fold(0, |mask, (set, bit)| mask | u8::from(*set) << bit)
        };
        Self(data.flags.iter().enumerate().map(mask).collect())
    }

    #[inline]
    pub fn closes(&self, state: u16, map: usize) -> bool {
        self.0[usize::from(state)] >> map & 1 != 0
    }
}

/// Spalten liegen am Stueck, das passt zum Gelaende wie zu den Hoehenkarten.
pub struct Proto {
    pub x: i32,
    pub z: i32,
    pub blocks: Box<[u16]>,
    pub biomes: Arc<Biomes>,
    /// Je Karte und Spalte die erste freie Hoehe
    pub heights: [[i16; 256]; 6],
    /// Orte, die noch einmal betrachtet werden, sobald die Umgebung fertig ist
    pub marks: Vec<u32>,
    /// Fluessigkeiten, die dann in Bewegung geraten
    pub flows: Vec<u32>,
    /// Bloecke, die dann ihren Halt pruefen
    pub wakes: Vec<u32>,
    /// Inhalt von Truhen, Mobkaefigen und dergleichen
    pub entities: FxHashMap<u32, Compound>,
    pub guests: Vec<Guest>,
}

/// Ein Wesen, das mit einem Bauwerk in die Welt kommt.
pub struct Guest {
    pub content: Compound,
    pub pos: [f64; 3],
    /// So lag das Bauteil, sein Bewohner dreht sich mit.
    pub flip: Flip,
    pub turn: Turn,
}

/// Spalte innerhalb des Chunks aus beliebigen Blockkoordinaten.
#[inline]
pub const fn column(x: i32, z: i32) -> usize {
    ((z & 15) << 4 | x & 15) as usize
}

#[inline]
pub const fn index(x: i32, y: i32, z: i32) -> usize {
    column(x, z) * HEIGHT as usize + (y - MIN_Y) as usize
}

impl Proto {
    pub fn new(x: i32, z: i32, biomes: Arc<Biomes>, air: u16) -> Self {
        let blocks = vec![air; 256 * HEIGHT as usize].into_boxed_slice();
        Self {
            x,
            z,
            blocks,
            biomes,
            heights: [[MIN_Y as i16; 256]; 6],
            marks: Vec::new(),
            flows: Vec::new(),
            wakes: Vec::new(),
            entities: FxHashMap::default(),
            guests: Vec::new(),
        }
    }

    #[inline]
    pub fn get(&self, x: i32, y: i32, z: i32) -> u16 {
        self.blocks[index(x, y, z)]
    }

    pub fn column(&self, x: i32, z: i32) -> &[u16] {
        &self.blocks[column(x, z) * HEIGHT as usize..][..HEIGHT as usize]
    }

    /// Setzt einen Block und fuehrt die angegebenen Hoehenkarten nach.
    #[inline]
    pub fn set(&mut self, opaque: &Opaque, maps: Range<usize>, x: i32, y: i32, z: i32, state: u16) {
        debug_assert!((MIN_Y..MAX_Y).contains(&y));
        self.blocks[index(x, y, z)] = state;
        let column = column(x, z);
        for map in maps {
            let first = i32::from(self.heights[map][column]);
            if y + 1 < first {
                continue;
            }
            if opaque.closes(state, map) {
                if y >= first {
                    self.heights[map][column] = (y + 1) as i16;
                }
            } else if first == y + 1 {
                self.heights[map][column] = self.search(opaque, map, column, y);
            }
        }
    }

    /// Oberster abschliessender Block unterhalb von `below`, plus eins.
    fn search(&self, opaque: &Opaque, map: usize, column: usize, below: i32) -> i16 {
        let blocks = &self.blocks[column * HEIGHT as usize..][..(below - MIN_Y) as usize];
        let found = blocks.iter().rposition(|state| opaque.closes(*state, map));
        found.map_or(MIN_Y, |i| MIN_Y + i as i32 + 1) as i16
    }

    pub fn rebuild(&mut self, opaque: &Opaque, maps: Range<usize>) {
        for map in maps {
            for column in 0..256 {
                self.heights[map][column] = self.search(opaque, map, column, MAX_Y);
            }
        }
    }

    pub fn height(&self, map: usize, x: i32, z: i32) -> i32 {
        i32::from(self.heights[map][column(x, z)])
    }
}
