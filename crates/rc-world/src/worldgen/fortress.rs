//! Nether fortresses: bridges and covered corridors above the lava, and the fossils between them.

use std::fmt::Write;
use std::sync::Arc;

use rc_data::GameData;
use rc_protocol::BlockPos;
use serde_json::Value;

use super::cells::Bounds;
use super::frame::{Drawing, Frame, ahead, beyond, facing_box};
use super::random::Random;
use super::relic::{cast, state};
use super::shape::{EAST, HORIZONTAL, NORTH, SOUTH, WEST, axis};
use super::stone::spawner;
use super::structure::{Model, Part, Piece, Plan, Site, Works};
use super::template::{Pose, Processor, Settings, Turn};
use super::turn::Flip;
use super::values::{Heights, field};
use crate::dim::Dim;

type Result<T> = std::result::Result<T, String>;

const MAX_DEPTH: i32 = 30;
/// Pieces may begin this far from the start.
const REACH: i32 = 112;
/// Between these heights the whole fortress lies.
const HEIGHTS: (i32, i32) = (48, 70);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Room {
    Straight,
    Crossing,
    Junction,
    Stairs,
    Throne,
    Entrance,
    Corridor,
    CorridorCrossing,
    RightTurn,
    LeftTurn,
    Steps,
    Balcony,
    Garden,
    /// Broken end of a bridge
    End,
}

const ROOMS: usize = Room::End as usize;

#[derive(Clone)]
struct Choice {
    room: Room,
    weight: i32,
    limit: i32,
    /// May follow itself
    repeats: bool,
    placed: i32,
}

const fn choice(room: Room, weight: i32, limit: i32, repeats: bool) -> Choice {
    Choice { room, weight, limit, repeats, placed: 0 }
}

/// Kind, weight and highest count, zero means any number
const BRIDGES: [Choice; 6] = [
    choice(Room::Straight, 30, 0, true),
    choice(Room::Crossing, 10, 4, false),
    choice(Room::Junction, 10, 4, false),
    choice(Room::Stairs, 10, 3, false),
    choice(Room::Throne, 5, 2, false),
    choice(Room::Entrance, 5, 1, false),
];
const CASTLE: [Choice; 7] = [
    choice(Room::Corridor, 25, 0, true),
    choice(Room::CorridorCrossing, 15, 5, false),
    choice(Room::RightTurn, 5, 10, false),
    choice(Room::LeftTurn, 5, 10, false),
    choice(Room::Steps, 10, 3, true),
    choice(Room::Balcony, 7, 2, false),
    choice(Room::Garden, 5, 2, false),
];

impl Room {
    /// Offset from the opening and size
    const fn shape(self) -> ([i32; 2], [i32; 3]) {
        match self {
            Self::Straight => ([-1, -3], [5, 10, 19]),
            Self::Crossing => ([-8, -3], [19, 10, 19]),
            Self::Junction => ([-2, 0], [7, 9, 7]),
            Self::Stairs => ([-2, 0], [7, 11, 7]),
            Self::Throne => ([-2, 0], [7, 8, 9]),
            Self::Entrance | Self::Garden => ([-5, -3], [13, 14, 13]),
            Self::Corridor | Self::CorridorCrossing | Self::RightTurn | Self::LeftTurn => ([-1, 0], [5, 7, 5]),
            Self::Steps => ([-1, -7], [5, 14, 10]),
            Self::Balcony => ([-3, 0], [9, 7, 9]),
            Self::End => ([-1, -3], [5, 10, 8]),
        }
    }

    /// Areas below which pillars reach down to the ground
    const fn footing(self) -> &'static [[i32; 4]] {
        match self {
            Self::Straight => &[[0, 0, 4, 2], [0, 16, 4, 18]],
            Self::Crossing => &[[7, 0, 11, 2], [7, 16, 11, 18], [0, 7, 2, 11], [16, 7, 18, 11]],
            Self::Junction | Self::Stairs | Self::Throne => &[[0, 0, 6, 6]],
            Self::Entrance | Self::Garden => &[[4, 0, 8, 2], [4, 10, 8, 12], [0, 4, 2, 8], [10, 4, 12, 8]],
            Self::Corridor | Self::CorridorCrossing | Self::RightTurn | Self::LeftTurn => &[[0, 0, 4, 4]],
            Self::Steps => &[[0, 0, 4, 9]],
            Self::Balcony => &[[0, 0, 8, 5]],
            Self::End => &[],
        }
    }
}

struct Cell {
    room: Room,
    bounds: Bounds,
    facing: usize,
    depth: i32,
    /// Treasure in turns, shape of the break at the end of a bridge
    detail: i32,
}

/// Fortress in the making.
struct Maze<'a> {
    random: &'a mut Random,
    cells: Vec<Cell>,
    pending: Vec<usize>,
    /// What is still available for bridges and for corridors
    options: [Vec<Choice>; 2],
    previous: Option<Room>,
}

impl Maze<'_> {
    fn create(&mut self, room: Room, foot: BlockPos, facing: usize, depth: i32) -> Option<Cell> {
        let (shift, size) = room.shape();
        let bounds = ahead(foot, facing, shift, size);
        if bounds.min.y <= 10 || self.cells.iter().any(|cell| cell.bounds.meets(&bounds)) {
            return None;
        }
        let detail = match room {
            Room::LeftTurn | Room::RightTurn => i32::from(self.random.below(3) == 0),
            Room::End => self.random.int(),
            _ => 0,
        };
        Some(Cell { room, bounds, facing, depth, detail })
    }

    fn choose(&mut self, foot: BlockPos, facing: usize, depth: i32, castle: bool) -> Option<Cell> {
        let options = &self.options[usize::from(castle)];
        let total: i32 = options.iter().map(|option| option.weight).sum();
        let open = options.iter().any(|option| option.limit > 0 && option.placed < option.limit);
        if open && total > 0 && depth <= MAX_DEPTH {
            for _ in 0..5 {
                let mut at = self.random.below(total);
                for i in 0..self.options[usize::from(castle)].len() {
                    let option = self.options[usize::from(castle)][i].clone();
                    at -= option.weight;
                    if at >= 0 {
                        continue;
                    }
                    if self.previous == Some(option.room) && !option.repeats {
                        break;
                    }
                    // If the piece does not fit, the next one in the list gets its turn right away.
                    if let Some(cell) = self.create(option.room, foot, facing, depth) {
                        let options = &mut self.options[usize::from(castle)];
                        options[i].placed += 1;
                        self.previous = Some(option.room);
                        if option.limit > 0 && options[i].placed >= option.limit {
                            options.remove(i);
                        }
                        return Some(cell);
                    }
                }
            }
        }
        self.create(Room::End, foot, facing, depth)
    }

    fn extend(&mut self, foot: BlockPos, facing: usize, depth: i32, castle: bool) {
        let start = self.cells[0].bounds.min;
        if (foot.x - start.x).abs() > REACH || (foot.z - start.z).abs() > REACH {
            // The game only draws the piece here, it does not build it.
            self.create(Room::End, foot, facing, depth);
            return;
        }
        if let Some(cell) = self.choose(foot, facing, depth + 1, castle) {
            self.pending.push(self.cells.len());
            self.cells.push(cell);
        }
    }

    /// Attaches new pieces to the exits of a piece.
    fn grow(&mut self, index: usize) {
        let Cell { room, bounds, facing, depth, .. } = self.cells[index];
        let [left, right] = if axis(facing) == 1 { [WEST, EAST] } else { [NORTH, SOUTH] };
        let mut exit = |face: usize, along: i32, up: i32, castle: bool| {
            self.extend(beyond(&bounds, face, along, up), face, depth, castle);
        };
        match room {
            Room::Straight => exit(facing, 1, 3, false),
            Room::Crossing => {
                exit(facing, 8, 3, false);
                exit(left, 8, 3, false);
                exit(right, 8, 3, false);
            }
            Room::Junction => {
                exit(facing, 2, 0, false);
                exit(left, 2, 0, false);
                exit(right, 2, 0, false);
            }
            Room::Stairs => exit(right, 2, 6, false),
            Room::Entrance => exit(facing, 5, 3, true),
            Room::Corridor | Room::Steps => exit(facing, 1, 0, true),
            Room::CorridorCrossing => {
                exit(facing, 1, 0, true);
                exit(left, 1, 0, true);
                exit(right, 1, 0, true);
            }
            Room::LeftTurn => exit(left, 1, 0, true),
            Room::RightTurn => exit(right, 1, 0, true),
            Room::Balcony => {
                let along = if matches!(facing, WEST | NORTH) { 5 } else { 1 };
                for side in [left, right] {
                    let castle = self.random.below(8) > 0;
                    self.extend(beyond(&bounds, side, along, 0), side, depth, castle);
                }
            }
            Room::Garden => {
                exit(facing, 5, 3, true);
                exit(facing, 5, 11, true);
            }
            Room::Throne | Room::End => {}
        }
    }
}

pub struct Fortress(Arc<Masonry>);

impl Fortress {
    pub fn new(data: &GameData) -> Result<Self> {
        Masonry::new(data).map(|masonry| Self(Arc::new(masonry)))
    }
}

impl Plan for Fortress {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        if !site.suits(site.corner(64)) {
            return Vec::new();
        }
        let corner = site.corner(64).offset(2, 0, 2);
        let random = &mut site.random;
        let facing = *random.pick(&HORIZONTAL);
        let bounds = facing_box(corner, facing, Room::Crossing.shape().1);
        let start = Cell { room: Room::Crossing, bounds, facing, depth: 0, detail: 0 };
        let options = [BRIDGES.to_vec(), CASTLE.to_vec()];
        let mut maze = Maze { random, cells: vec![start], pending: Vec::new(), options, previous: None };
        maze.grow(0);
        while !maze.pending.is_empty() {
            let next = maze.random.below(maze.pending.len() as i32) as usize;
            let next = maze.pending.remove(next);
            maze.grow(next);
        }
        let cells = maze.cells;
        let whole = cells.iter().fold(cells[0].bounds, |all, cell| all.joined(&cell.bounds));
        let (lowest, highest) = HEIGHTS;
        let room = highest - lowest + 1 - whole.size()[1];
        let bottom = if room > 1 { lowest + random.below(room) } else { lowest };
        let up = bottom - whole.min.y;
        let pieces = cells.into_iter().map(|cell| {
            let bounds = cell.bounds.at_height(cell.bounds.min.y + up);
            Piece::new(bounds, CellPart(self.0.clone(), cell))
        });
        pieces.collect()
    }
}

struct Masonry {
    bricks: u16,
    spawner: u16,
    rooms: [Drawing; ROOMS],
}

const NAMES: [(&str, &str); 5] = [
    ("brick", "nether_bricks"),
    ("fence_ns", "nether_brick_fence[north=true,south=true]"),
    ("fence_we", "nether_brick_fence[west=true,east=true]"),
    ("fence_nse", "nether_brick_fence[north=true,south=true,east=true]"),
    ("fence_nsw", "nether_brick_fence[north=true,south=true,west=true]"),
];

const STRAIGHT: &str = "
    0 3 0 4 4 18 brick; 1 5 0 3 7 18 air; 0 5 0 0 5 18 brick; 4 5 0 4 5 18 brick; 0 2 0 4 2 5 brick
    0 2 13 4 2 18 brick; 0 0 0 4 1 3 brick; 0 0 15 4 1 18 brick
    0 1 1 0 4 1 fence_nse; 0 3 4 0 4 4 fence_nse; 0 3 14 0 4 14 fence_nse; 0 1 17 0 4 17 fence_nse
    4 1 1 4 4 1 fence_nsw; 4 3 4 4 4 4 fence_nsw; 4 3 14 4 4 14 fence_nsw; 4 1 17 4 4 17 fence_nsw";
const CROSSING: &str = "
    7 3 0 11 4 18 brick; 0 3 7 18 4 11 brick; 8 5 0 10 7 18 air; 0 5 8 18 7 10 air; 7 5 0 7 5 7 brick
    7 5 11 7 5 18 brick; 11 5 0 11 5 7 brick; 11 5 11 11 5 18 brick; 0 5 7 7 5 7 brick; 11 5 7 18 5 7 brick
    0 5 11 7 5 11 brick; 11 5 11 18 5 11 brick; 7 2 0 11 2 5 brick; 7 2 13 11 2 18 brick; 7 0 0 11 1 3 brick
    7 0 15 11 1 18 brick; 0 2 7 5 2 11 brick; 13 2 7 18 2 11 brick; 0 0 7 3 1 11 brick; 15 0 7 18 1 11 brick";
const JUNCTION: &str = "
    0 0 0 6 1 6 brick; 0 2 0 6 7 6 air; 0 2 0 1 6 0 brick; 0 2 6 1 6 6 brick; 5 2 0 6 6 0 brick
    5 2 6 6 6 6 brick; 0 2 0 0 6 1 brick; 0 2 5 0 6 6 brick; 6 2 0 6 6 1 brick; 6 2 5 6 6 6 brick
    2 6 0 4 6 0 brick; 2 5 0 4 5 0 fence_we; 2 6 6 4 6 6 brick; 2 5 6 4 5 6 fence_we
    0 6 2 0 6 4 brick; 0 5 2 0 5 4 fence_ns; 6 6 2 6 6 4 brick; 6 5 2 6 5 4 fence_ns";
const STAIRS: &str = "
    0 0 0 6 1 6 brick; 0 2 0 6 10 6 air; 0 2 0 1 8 0 brick; 5 2 0 6 8 0 brick; 0 2 1 0 8 6 brick
    6 2 1 6 8 6 brick; 1 2 6 5 8 6 brick; 0 3 2 0 5 4 fence_ns; 6 3 2 6 5 2 fence_ns; 6 3 4 6 5 4 fence_ns
    5 2 5 brick; 4 2 5 4 3 5 brick; 3 2 5 3 4 5 brick; 2 2 5 2 5 5 brick; 1 2 5 1 6 5 brick; 1 7 1 5 7 4 brick
    6 8 2 6 8 4 air; 2 6 0 4 8 0 brick; 2 5 0 4 5 0 fence_we";
const THRONE: &str = "
    0 2 0 6 7 7 air; 1 0 0 5 1 7 brick; 1 2 1 5 2 7 brick; 1 3 2 5 3 7 brick; 1 4 3 5 4 7 brick
    1 2 0 1 4 2 brick; 5 2 0 5 4 2 brick; 1 5 2 1 5 3 brick; 5 5 2 5 5 3 brick; 0 5 3 0 5 8 brick
    6 5 3 6 5 8 brick; 1 5 8 5 5 8 brick
    1 6 3 nether_brick_fence[west=true]; 5 6 3 nether_brick_fence[east=true]
    0 6 3 nether_brick_fence[east=true,north=true]; 6 6 3 nether_brick_fence[west=true,north=true]
    0 6 4 0 6 7 fence_ns; 6 6 4 6 6 7 fence_ns
    0 6 8 nether_brick_fence[east=true,south=true]; 6 6 8 nether_brick_fence[west=true,south=true]
    1 6 8 5 6 8 fence_we; 1 7 8 nether_brick_fence[east=true]; 2 7 8 4 7 8 fence_we
    5 7 8 nether_brick_fence[west=true]; 2 8 8 nether_brick_fence[east=true]; 3 8 8 fence_we
    4 8 8 nether_brick_fence[west=true]";
const HALL: &str = "
    0 3 0 12 4 12 brick; 0 5 0 12 13 12 air; 0 5 0 1 12 12 brick; 11 5 0 12 12 12 brick; 2 5 11 4 12 12 brick
    8 5 11 10 12 12 brick; 5 9 11 7 12 12 brick; 2 5 0 4 12 1 brick; 8 5 0 10 12 1 brick; 5 9 0 7 12 1 brick
    2 11 2 10 12 10 brick; 4 2 0 8 2 12 brick; 0 2 4 12 2 8 brick; 4 0 0 8 1 3 brick; 4 0 9 8 1 12 brick
    0 0 4 3 1 8 brick; 9 0 4 12 1 8 brick
    0 13 0 nether_brick_fence[north=true,east=true]; 0 13 12 nether_brick_fence[south=true,east=true]
    12 13 12 nether_brick_fence[south=true,west=true]; 12 13 0 nether_brick_fence[north=true,west=true]
";
const WELL: &str = "
    5 8 0 7 8 0 nether_brick_fence; 5 5 5 7 5 7 brick; 6 1 6 6 4 6 air; 6 0 6 brick; 6 5 6 lava";
const BEDS: &str = "
    5 12 11 7 12 11 nether_brick_stairs[facing=north]
    5 6 7 5 7 7 fence_nse; 7 6 7 7 7 7 fence_nsw; 5 13 12 7 13 12 air; 2 5 2 3 5 3 brick; 2 5 9 3 5 10 brick
    2 5 4 2 5 8 brick; 9 5 2 10 5 3 brick; 9 5 9 10 5 10 brick; 10 5 4 10 5 8 brick
    4 5 2 4 5 3 nether_brick_stairs[facing=west]; 4 5 9 4 5 10 nether_brick_stairs[facing=west]
    8 5 2 8 5 3 nether_brick_stairs[facing=east]; 8 5 9 8 5 10 nether_brick_stairs[facing=east]
    3 4 4 4 4 8 soul_sand; 8 4 4 9 4 8 soul_sand; 3 5 4 4 5 8 nether_wart; 8 5 4 9 5 8 nether_wart";
const CORRIDOR: &str = "
    0 0 0 4 1 4 brick; 0 2 0 4 5 4 air; 0 2 0 0 5 4 brick; 4 2 0 4 5 4 brick; 0 3 1 0 4 1 fence_ns
    0 3 3 0 4 3 fence_ns; 4 3 1 4 4 1 fence_ns; 4 3 3 4 4 3 fence_ns; 0 6 0 4 6 4 brick";
const CORRIDOR_CROSSING: &str = "
    0 0 0 4 1 4 brick; 0 2 0 4 5 4 air; 0 2 0 0 5 0 brick; 4 2 0 4 5 0 brick; 0 2 4 0 5 4 brick
    4 2 4 4 5 4 brick; 0 6 0 4 6 4 brick";
const LEFT_TURN: &str = "
    0 0 0 4 1 4 brick; 0 2 0 4 5 4 air; 4 2 0 4 5 4 brick; 4 3 1 4 4 1 fence_ns; 4 3 3 4 4 3 fence_ns
    0 2 0 0 5 0 brick; 0 2 4 3 5 4 brick; 1 3 4 1 4 4 fence_we; 3 3 4 3 4 4 fence_we; 0 6 0 4 6 4 brick";
const RIGHT_TURN: &str = "
    0 0 0 4 1 4 brick; 0 2 0 4 5 4 air; 0 2 0 0 5 4 brick; 0 3 1 0 4 1 fence_ns; 0 3 3 0 4 3 fence_ns
    4 2 0 4 5 0 brick; 1 2 4 4 5 4 brick; 1 3 4 1 4 4 fence_we; 3 3 4 3 4 4 fence_we; 0 6 0 4 6 4 brick";
const BALCONY: &str = "
    0 0 0 8 1 8 brick; 0 2 0 8 5 8 air; 0 6 0 8 6 5 brick; 0 2 0 2 5 0 brick; 6 2 0 8 5 0 brick
    1 3 0 1 4 0 fence_we; 7 3 0 7 4 0 fence_we; 0 2 4 8 2 8 brick; 1 1 4 2 2 4 air; 6 1 4 7 2 4 air
    1 3 8 7 3 8 fence_we; 0 3 8 nether_brick_fence[east=true,south=true]
    8 3 8 nether_brick_fence[west=true,south=true]; 0 3 6 0 3 7 fence_ns; 8 3 6 8 3 7 fence_ns
    0 3 4 0 5 5 brick; 8 3 4 8 5 5 brick; 1 3 5 2 5 5 brick; 6 3 5 7 5 5 brick
    1 4 5 1 5 5 fence_we; 7 4 5 7 5 5 fence_we";

/// Tall hall with battlements and windows, the shell of two rooms
fn hall() -> String {
    let mut out = HALL.to_owned();
    for i in (1..=11).step_by(2) {
        _ = writeln!(out, "{i} 10 0 {i} 11 0 fence_we; {i} 10 12 {i} 11 12 fence_we");
        _ = writeln!(out, "0 10 {i} 0 11 {i} fence_ns; 12 10 {i} 12 11 {i} fence_ns");
        _ = writeln!(out, "{i} 13 0 brick; {i} 13 12 brick; 0 13 {i} brick; 12 13 {i} brick");
        if i < 11 {
            let i = i + 1;
            _ = writeln!(out, "{i} 13 0 fence_we; {i} 13 12 fence_we; 0 13 {i} fence_ns; 12 13 {i} fence_ns");
        }
    }
    for z in (3..=9).step_by(2) {
        _ = writeln!(out, "1 7 {z} 1 8 {z} fence_nsw; 11 7 {z} 11 8 {z} fence_nse");
    }
    out
}

/// Staircase between the beds of nether wart
fn garden() -> String {
    let mut out = hall();
    for i in 0..=6 {
        let z = i + 4;
        _ = writeln!(out, "5 {0} {z} 7 {0} {z} nether_brick_stairs[facing=north]", 5 + i);
        if (5..=8).contains(&z) {
            _ = writeln!(out, "5 5 {z} 7 {} {z} brick", i + 4);
        } else if z >= 9 {
            _ = writeln!(out, "5 8 {z} 7 {} {z} brick", i + 4);
        }
        if i >= 1 {
            _ = writeln!(out, "5 {} {z} 7 {} {z} air", 6 + i, 9 + i);
        }
    }
    out + BEDS
}

fn steps() -> String {
    let mut out = String::new();
    for z in 0..=9 {
        let floor = (7 - z).max(1);
        let roof = (floor + 5).max(14 - z).min(13);
        _ = writeln!(out, "0 0 {z} 4 {floor} {z} brick; 1 {} {z} 3 {} {z} air", floor + 1, roof - 1);
        if z <= 6 {
            _ = writeln!(out, "1 {0} {z} 3 {0} {z} nether_brick_stairs[facing=south]", floor + 1);
        }
        _ = writeln!(out, "0 {roof} {z} 4 {roof} {z} brick");
        for x in [0, 4] {
            _ = writeln!(out, "{x} {} {z} {x} {} {z} brick", floor + 1, roof - 1);
        }
        if z % 2 == 0 {
            _ = writeln!(out, "0 {0} {z} 0 {1} {z} fence_ns; 4 {0} {z} 4 {1} {z} fence_ns", floor + 2, floor + 3);
        }
    }
    out
}

impl Masonry {
    fn new(data: &GameData) -> Result<Self> {
        let draw = |text: &str| Drawing::with_names(data, &NAMES, text);
        Ok(Self {
            bricks: state(data, "nether_bricks")?,
            spawner: state(data, "spawner")?,
            // In the order of the rooms
            rooms: [
                draw(STRAIGHT)?,
                draw(CROSSING)?,
                draw(JUNCTION)?,
                draw(STAIRS)?,
                draw(THRONE)?,
                draw(&(hall() + WELL))?,
                draw(CORRIDOR)?,
                draw(CORRIDOR_CROSSING)?,
                draw(RIGHT_TURN)?,
                draw(LEFT_TURN)?,
                draw(&steps())?,
                draw(BALCONY)?,
                draw(&garden())?,
            ],
        })
    }
}

struct CellPart(Arc<Masonry>, Cell);

impl Part for CellPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        const LOOT: &str = "chests/nether_bridge";
        let Self(masonry, cell) = self;
        let bounds = works.bounds;
        let mut frame = Frame::new(works, bounds, Some(cell.facing));
        if cell.room == Room::End {
            crumble(&mut frame, masonry.bricks, cell.detail);
            return;
        }
        frame.draw(&masonry.rooms[cell.room as usize], random);
        match cell.room {
            Room::LeftTurn if cell.detail != 0 => _ = frame.chest(random, 3, 2, 3, LOOT),
            Room::RightTurn if cell.detail != 0 => _ = frame.chest(random, 1, 2, 3, LOOT),
            Room::Throne => {
                let p = frame.at(3, 5, 5);
                if frame.inside(p) {
                    frame.works.region.set(p, masonry.spawner);
                    frame.works.region.furnish(p, spawner("blaze"));
                }
            }
            _ => {}
        }
        for [x0, z0, x1, z1] in cell.room.footing() {
            for (x, z) in (*x0..=*x1).flat_map(|x| (*z0..=*z1).map(move |z| (x, z))) {
                frame.pillar_down(masonry.bricks, x, -1, z);
            }
        }
    }
}

/// A bridge breaks off here.
fn crumble(frame: &mut Frame<'_, '_, '_>, bricks: u16, seed: i32) {
    let mut random = Random::linear(i64::from(seed));
    for (x, y) in (0..=4).flat_map(|x| (3..=4).map(move |y| (x, y))) {
        frame.fill([x, y, 0, x, y, random.below(8)], bricks);
    }
    for x in [0, 4] {
        frame.fill([x, 5, 0, x, 5, random.below(8)], bricks);
    }
    for x in 0..=4 {
        frame.fill([x, 2, 0, x, 2, random.below(5)], bricks);
    }
    for (x, y) in (0..=4).flat_map(|x| (0..=1).map(move |y| (x, y))) {
        frame.fill([x, y, 0, x, y, random.below(3)], bricks);
    }
}

// --- Fossils

const FOSSILS: usize = 14;

pub struct Fossils {
    heights: Heights,
    models: Vec<Arc<Model>>,
    rules: Arc<Processor>,
    /// Lies next to some of them.
    ghast: u16,
}

struct FossilPart {
    model: Arc<Model>,
    rules: Arc<Processor>,
    p: BlockPos,
    turn: Turn,
    ghast: u16,
}

impl Fossils {
    pub fn new(data: &'static GameData, json: &Value) -> Result<Self> {
        let models = (1..=FOSSILS).map(|i| Arc::new(Model::new(data, &format!("nether_fossils/fossil_{i}"))));
        Ok(Self {
            heights: Heights::parse(field(json, "height")?, Dim::Nether)?,
            models: models.collect(),
            rules: Arc::new(Processor::ignore(data, &["structure_block", "air"])),
            ghast: state(data, "dried_ghast")?,
        })
    }
}

impl Plan for Fossils {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        let corner = site.corner(0);
        let x = corner.x + site.random.below(16);
        let z = corner.z + site.random.below(16);
        let mut y = self.heights.get(&mut site.random);
        let sea = Dim::Nether.sea_level();
        let column = site.world.raw_column(x, z);
        let data = site.world.tables.data;
        let at = |y: i32| column.get((y - super::MIN_Y) as usize).copied().unwrap_or(0);
        while y > sea {
            y -= 1;
            if data.is_air(at(y + 1)) && data.is_sturdy(at(y), super::shape::UP) {
                break;
            }
        }
        let p = BlockPos::new(x, y, z);
        if y <= sea || !site.suits(p) {
            return Vec::new();
        }
        let turn = *site.random.pick(&Turn::ALL);
        let model = site.random.pick(&self.models).clone();
        let bounds = model.get().bounds(p, &turn.into());
        vec![Piece::new(bounds, FossilPart { model, rules: self.rules.clone(), p, turn, ghast: self.ghast })]
    }
}

impl Part for FossilPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let bounds = works.bounds;
        works.clip = works.clip.joined(&bounds);
        let pose = Pose { flip: Flip::None, ..Pose::from(self.turn) };
        let settings = Settings { pose, processors: vec![&*self.rules], ..Settings::default() };
        cast(works, random, &self.model, self.p, settings, |_, _, _, _| ());
        let center = bounds.center();
        let mut own = Random::linear(works.world.seed).positional().at(center.x, center.y, center.z);
        if own.f32() < 0.5 {
            let [width, _, depth] = bounds.size();
            let x = bounds.min.x + own.below(width);
            let p = BlockPos::new(x, bounds.min.y, bounds.min.z + own.below(depth));
            let region = &mut *works.region;
            if region.is_air(p) {
                let turn = *own.pick(&Turn::ALL);
                region.set(p, region.tables.turns.turned(self.ghast, turn));
            }
        }
    }
}
