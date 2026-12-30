//! Cities of the End: houses, towers, bridges and ships.

use std::sync::Arc;

use rc_data::GameData;
use rc_protocol::{BlockPos, Compound, Nbt};

use super::cells::Bounds;
use super::proto::RAW_SURFACE;
use super::random::Random;
use super::relic::{cast, resident};
use super::shape::{DOWN, SOUTH};
use super::stone::sealed;
use super::structure::{Model, Part, Piece, Plan, Site, Works};
use super::template::{Processor, Settings};
use super::turn::{Flip, Pose, Turn};

const NAMES: [&str; 19] = [
    "base_floor",
    "base_roof",
    "second_floor_1",
    "second_floor_2",
    "second_roof",
    "third_floor_1",
    "third_floor_2",
    "third_roof",
    "tower_base",
    "tower_piece",
    "tower_top",
    "fat_tower_base",
    "fat_tower_middle",
    "fat_tower_top",
    "bridge_end",
    "bridge_piece",
    "bridge_steep_stairs",
    "bridge_gentle_stairs",
    "ship",
];
/// Sections nest at most this deep.
const DEEPEST: i32 = 8;
/// Lowest ground on which a city stands
const LOWEST: i32 = 60;

type Bridges = [(Turn, [i32; 3]); 4];
const TOWER_BRIDGES: Bridges =
    [(Turn::NONE, [1, -1, 0]), (Turn::RIGHT, [6, -1, 1]), (Turn::LEFT, [0, -1, 5]), (Turn::HALF, [5, -1, 6])];
const FAT_TOWER_BRIDGES: Bridges =
    [(Turn::NONE, [4, -1, 0]), (Turn::RIGHT, [12, -1, 4]), (Turn::LEFT, [0, -1, 8]), (Turn::HALF, [8, -1, 12])];

struct Kit {
    models: Vec<Model>,
    /// Pieces that replace what is there also bring their air.
    solid: Processor,
    hollow: Processor,
}

pub struct City(Arc<Kit>);

impl City {
    pub fn new(data: &'static GameData) -> Self {
        Self(Arc::new(Kit {
            models: NAMES.iter().map(|name| Model::new(data, &format!("end_city/{name}"))).collect(),
            solid: Processor::ignore(data, &["structure_block"]),
            hollow: Processor::ignore(data, &["structure_block", "air"]),
        }))
    }
}

/// A planned piece
#[derive(Clone, Copy)]
struct Block {
    model: usize,
    p: BlockPos,
    turn: Turn,
    solid: bool,
    bounds: Bounds,
    /// Pieces of the same section share a number and may touch each other.
    section: i32,
}

#[derive(Clone, Copy)]
enum Section {
    House([i32; 3]),
    Tower,
    Bridge,
    FatTower,
}

struct Architect<'a> {
    kit: &'a Kit,
    random: &'a mut Random,
    has_ship: bool,
}

const fn pose(turn: Turn) -> Pose {
    Pose { flip: Flip::None, turn, pivot: [0, 0] }
}

impl Architect<'_> {
    fn block(&self, name: &str, p: BlockPos, turn: Turn, solid: bool) -> Block {
        let model = NAMES.iter().position(|known| *known == name).unwrap_or(0);
        let bounds = self.kit.models[model].get().bounds(p, &pose(turn));
        Block { model, p, turn, solid, bounds, section: 0 }
    }

    /// Adds a piece whose offset is measured along the piece it follows.
    fn add(
        &self,
        pieces: &mut Vec<Block>,
        parent: Block,
        [x, y, z]: [i32; 3],
        name: &str,
        turn: Turn,
        solid: bool,
    ) -> Block {
        let by = pose(parent.turn).apply(BlockPos::new(x, y, z));
        let block = self.block(name, parent.p.offset(by.x, by.y, by.z), turn, solid);
        pieces.push(block);
        block
    }

    /// Adds a section unless it collides with one that is already there.
    fn extend(&mut self, section: Section, depth: i32, parent: Block, pieces: &mut Vec<Block>) -> bool {
        if depth > DEEPEST {
            return false;
        }
        let mut parts = Vec::new();
        let done = match section {
            Section::House(offset) => self.house(depth, parent, offset, &mut parts),
            Section::Tower => self.tower(depth, parent, &mut parts),
            Section::Bridge => self.bridge(depth, parent, &mut parts),
            Section::FatTower => self.fat_tower(depth, parent, &mut parts),
        };
        if !done {
            return false;
        }
        let number = self.random.int();
        for part in &mut parts {
            part.section = number;
            let hit = pieces.iter().find(|other| other.bounds.meets(&part.bounds));
            if hit.is_some_and(|hit| hit.section != parent.section) {
                return false;
            }
        }
        pieces.append(&mut parts);
        true
    }

    fn house(&mut self, depth: i32, parent: Block, offset: [i32; 3], pieces: &mut Vec<Block>) -> bool {
        let turn = parent.turn;
        let floor = self.add(pieces, parent, offset, "base_floor", turn, true);
        let top = match self.random.below(3) {
            0 => {
                self.add(pieces, floor, [-1, 4, -1], "base_roof", turn, true);
                return true;
            }
            1 => {
                let second = self.add(pieces, floor, [-1, 0, -1], "second_floor_2", turn, false);
                self.add(pieces, second, [-1, 8, -1], "second_roof", turn, false)
            }
            _ => {
                let second = self.add(pieces, floor, [-1, 0, -1], "second_floor_2", turn, false);
                let third = self.add(pieces, second, [-1, 4, -1], "third_floor_2", turn, false);
                self.add(pieces, third, [-1, 8, -1], "third_roof", turn, true)
            }
        };
        self.extend(Section::Tower, depth + 1, top, pieces);
        true
    }

    fn bridges(&mut self, depth: i32, from: Block, turn: Turn, bridges: Bridges, pieces: &mut Vec<Block>) {
        for (by, offset) in bridges {
            if self.random.coin() {
                let start = self.add(pieces, from, offset, "bridge_end", turn.then(by), true);
                self.extend(Section::Bridge, depth + 1, start, pieces);
            }
        }
    }

    fn tower(&mut self, depth: i32, parent: Block, pieces: &mut Vec<Block>) -> bool {
        let turn = parent.turn;
        let offset = [3 + self.random.below(2), -3, 3 + self.random.below(2)];
        let base = self.add(pieces, parent, offset, "tower_base", turn, true);
        let mut last = self.add(pieces, base, [0, 7, 0], "tower_piece", turn, true);
        let mut crossing = (self.random.below(3) == 0).then_some(last);
        let height = 1 + self.random.below(3);
        for i in 0..height {
            last = self.add(pieces, last, [0, 4, 0], "tower_piece", turn, true);
            if i < height - 1 && self.random.coin() {
                crossing = Some(last);
            }
        }
        if let Some(crossing) = crossing {
            self.bridges(depth, crossing, turn, TOWER_BRIDGES, pieces);
        } else if depth != DEEPEST - 1 {
            return self.extend(Section::FatTower, depth + 1, last, pieces);
        }
        self.add(pieces, last, [-1, 4, -1], "tower_top", turn, true);
        true
    }

    fn bridge(&mut self, depth: i32, parent: Block, pieces: &mut Vec<Block>) -> bool {
        let turn = parent.turn;
        let length = self.random.below(4) + 1;
        let mut last = self.add(pieces, parent, [0, 0, -4], "bridge_piece", turn, true);
        // What follows may touch the beginning of the bridge.
        last.section = -1;
        if let Some(first) = pieces.last_mut() {
            first.section = -1;
        }
        let mut rise = 0;
        for _ in 0..length {
            if self.random.coin() {
                last = self.add(pieces, last, [0, rise, -4], "bridge_piece", turn, true);
                rise = 0;
            } else {
                let (name, z) = match self.random.coin() {
                    true => ("bridge_steep_stairs", -4),
                    false => ("bridge_gentle_stairs", -8),
                };
                last = self.add(pieces, last, [0, rise, z], name, turn, true);
                rise = 4;
            }
        }
        if !self.has_ship && self.random.below(10 - depth) == 0 {
            let offset = [-8 + self.random.below(8), rise, -70 + self.random.below(10)];
            self.add(pieces, last, offset, "ship", turn, true);
            self.has_ship = true;
        } else if !self.extend(Section::House([-3, rise + 1, -11]), depth + 1, last, pieces) {
            return false;
        }
        self.add(pieces, last, [4, rise, 0], "bridge_end", turn.then(Turn::HALF), true);
        if let Some(end) = pieces.last_mut() {
            end.section = -1;
        }
        true
    }

    fn fat_tower(&mut self, depth: i32, parent: Block, pieces: &mut Vec<Block>) -> bool {
        let turn = parent.turn;
        let base = self.add(pieces, parent, [-3, 4, -3], "fat_tower_base", turn, true);
        let mut last = self.add(pieces, base, [0, 4, 0], "fat_tower_middle", turn, true);
        for _ in 0..2 {
            if self.random.below(3) == 0 {
                break;
            }
            last = self.add(pieces, last, [0, 8, 0], "fat_tower_middle", turn, true);
            self.bridges(depth, last, turn, FAT_TOWER_BRIDGES, pieces);
        }
        self.add(pieces, last, [-2, 8, -2], "fat_tower_top", turn, true);
        true
    }
}

impl Plan for City {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        let corner = site.corner(0).offset(7, 0, 7);
        if !site.suits(corner) {
            return Vec::new();
        }
        let turn = *site.random.pick(&Turn::ALL);
        let (dx, dz) = [(5, 5), (-5, 5), (-5, -5), (5, -5)][turn.quarters()];
        let ground = site.corners(RAW_SURFACE, corner.x, corner.z, dx, dz);
        let y = ground.into_iter().min().unwrap_or(0);
        if y < LOWEST {
            return Vec::new();
        }
        let mut pieces = Vec::new();
        let mut architect = Architect { kit: &self.0, random: &mut site.random, has_ship: false };
        let floor = architect.block("base_floor", corner.offset(0, y, 0), turn, true);
        pieces.push(floor);
        let second = architect.add(&mut pieces, floor, [-1, 0, -1], "second_floor_1", turn, false);
        let third = architect.add(&mut pieces, second, [-1, 4, -1], "third_floor_1", turn, false);
        let roof = architect.add(&mut pieces, third, [-1, 8, -1], "third_roof", turn, true);
        architect.extend(Section::Tower, 1, roof, &mut pieces);
        pieces.into_iter().map(|block| Piece::new(block.bounds, CityPart { kit: self.0.clone(), block })).collect()
    }
}

struct CityPart {
    kit: Arc<Kit>,
    block: Block,
}

impl Part for CityPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let Block { model, p, turn, solid, .. } = self.block;
        let rules = if solid { &self.kit.solid } else { &self.kit.hollow };
        let settings = Settings { pose: pose(turn), processors: vec![rules], guests: false, ..Settings::default() };
        cast(works, random, &self.kit.models[model], p, settings, |works, random, name, p| {
            let middle = [f64::from(p.x) + 0.5, f64::from(p.y), f64::from(p.z) + 0.5];
            if name.starts_with("Chest") {
                let chest = p.step(DOWN);
                let region = &mut *works.region;
                if works.clip.contains(chest) && region.tables.is(region.get(chest), region.tables.blocks.chest) {
                    region.furnish(chest, sealed("chest", "chests/end_city_treasure", random.long()));
                }
            } else if name.starts_with("Sentry") {
                works.region.invite(resident("shulker"), middle);
            } else if name.starts_with("Elytra") {
                let elytra = Compound::new().with("id", "minecraft:elytra").with("count", 1);
                let frame = Compound::new()
                    .with("id", "minecraft:item_frame")
                    .with("Item", elytra)
                    .with("Facing", Nbt::Byte(turn.face(SOUTH) as i8))
                    .with("block_pos", Nbt::IntArray(vec![p.x, p.y, p.z]));
                works.region.invite(frame, middle);
            }
        });
    }
}
