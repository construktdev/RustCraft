//! Strongholds: a labyrinth of corridors and rooms containing exactly one End portal.

use std::sync::Arc;

use rc_data::GameData;
use rc_protocol::BlockPos;

use super::cells::Bounds;
use super::frame::{Drawing, Frame, ahead, beyond, facing_box};
use super::mine::sink;
use super::random::{Random, origin_random};
use super::relic::state;
use super::shape::{EAST, HORIZONTAL, NORTH, SOUTH, WEST, axis};
use super::stone::spawner;
use super::structure::{Part, Piece, Plan, Site, Works};

type Result<T> = std::result::Result<T, String>;

const MAX_DEPTH: i32 = 50;
/// Pieces may begin this far from the start.
const REACH: i32 = 112;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Door {
    Opening,
    Wood,
    Grate,
    Iron,
}

impl Door {
    fn random(random: &mut Random) -> Self {
        [Self::Opening, Self::Opening, Self::Wood, Self::Grate, Self::Iron][random.below(5) as usize]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Room {
    Straight,
    Prison,
    LeftTurn,
    RightTurn,
    Crossing,
    Flight,
    Spiral,
    FiveWays,
    ChestCorridor,
    Library,
    Portal,
    /// Connects two pieces that almost touch.
    Filler,
}

struct Choice {
    room: Room,
    weight: i32,
    limit: i32,
    placed: i32,
}

/// Kind, weight and highest count, zero means any number
const ROOMS: [(Room, i32, i32); 11] = [
    (Room::Straight, 40, 0),
    (Room::Prison, 5, 5),
    (Room::LeftTurn, 20, 0),
    (Room::RightTurn, 20, 0),
    (Room::Crossing, 10, 6),
    (Room::Flight, 5, 5),
    (Room::Spiral, 5, 5),
    (Room::FiveWays, 5, 4),
    (Room::ChestCorridor, 5, 4),
    (Room::Library, 10, 2),
    (Room::Portal, 20, 1),
];

struct Cell {
    room: Room,
    bounds: Bounds,
    facing: usize,
    door: Door,
    /// Open sides, for crossings also the furnishing
    ways: u8,
    depth: i32,
}

impl Choice {
    const fn is_left(&self) -> bool {
        self.limit == 0 || self.placed < self.limit
    }

    const fn suits(&self, depth: i32) -> bool {
        let deep_enough = match self.room {
            Room::Library => depth > 4,
            Room::Portal => depth > 5,
            _ => true,
        };
        self.is_left() && deep_enough
    }
}

/// Stronghold in the making.
struct Maze<'a> {
    random: &'a mut Random,
    cells: Vec<Cell>,
    pending: Vec<usize>,
    options: Vec<Choice>,
    previous: Option<Room>,
    /// This piece comes next if it fits.
    imposed: Option<Room>,
}

impl Maze<'_> {
    fn collision(&self, bounds: &Bounds) -> Option<Bounds> {
        self.cells.iter().map(|cell| cell.bounds).find(|other| other.meets(bounds))
    }

    fn fits(&self, foot: BlockPos, facing: usize, shift: [i32; 2], size: [i32; 3]) -> Option<Bounds> {
        let bounds = ahead(foot, facing, shift, size);
        (bounds.min.y > 10 && self.collision(&bounds).is_none()).then_some(bounds)
    }

    fn create(&mut self, room: Room, foot: BlockPos, facing: usize, depth: i32) -> Option<Cell> {
        let (shift, size) = match room {
            Room::Straight | Room::ChestCorridor => ([-1, -1], [5, 5, 7]),
            Room::Prison => ([-1, -1], [9, 5, 11]),
            Room::LeftTurn | Room::RightTurn => ([-1, -1], [5, 5, 5]),
            Room::Crossing => ([-4, -1], [11, 7, 11]),
            Room::Flight => ([-1, -7], [5, 11, 8]),
            Room::Spiral => ([-1, -7], [5, 11, 5]),
            Room::FiveWays => ([-4, -3], [10, 9, 11]),
            Room::Library => ([-4, -1], [14, 11, 15]),
            Room::Portal => ([-4, -1], [11, 8, 16]),
            Room::Filler => return self.filler(foot, facing, depth),
        };
        let bounds = match self.fits(foot, facing, shift, size) {
            None if room == Room::Library => self.fits(foot, facing, shift, [14, 6, 15]),
            bounds => bounds,
        }?;
        let random = &mut *self.random;
        let door = if room == Room::Portal { Door::Grate } else { Door::random(random) };
        let ways = match room {
            Room::Straight => u8::from(random.below(2) == 0) | u8::from(random.below(2) == 0) << 1,
            Room::Crossing => random.below(5) as u8,
            Room::FiveWays => {
                let low = [(); 3].map(|()| u8::from(random.coin()));
                low[0] | low[1] << 1 | low[2] << 2 | u8::from(random.below(3) > 0) << 3
            }
            _ => 0,
        };
        Some(Cell { room, bounds, facing, door, ways, depth })
    }

    fn filler(&self, foot: BlockPos, facing: usize, depth: i32) -> Option<Cell> {
        let bounds = |length: i32| ahead(foot, facing, [-1, -1], [5, 5, length]);
        let other = self.collision(&bounds(4))?;
        if other.min.y != bounds(4).min.y {
            return None;
        }
        let length = [2, 1].into_iter().find(|length| !other.meets(&bounds(*length)))?;
        let bounds = bounds(length + 1);
        let cell = Cell { room: Room::Filler, bounds, facing, door: Door::Opening, ways: 0, depth };
        (bounds.min.y > 1).then_some(cell)
    }

    fn choose(&mut self, foot: BlockPos, facing: usize, depth: i32) -> Option<Cell> {
        if !self.options.iter().any(|option| option.limit > 0 && option.placed < option.limit) {
            return None;
        }
        let total = self.options.iter().map(|option| option.weight).sum();
        if let Some(room) = self.imposed.take()
            && let Some(cell) = self.create(room, foot, facing, depth)
        {
            return Some(cell);
        }
        for _ in 0..5 {
            let mut at = self.random.below(total);
            for i in 0..self.options.len() {
                let option = &self.options[i];
                at -= option.weight;
                if at >= 0 {
                    continue;
                }
                let room = option.room;
                if !option.suits(depth) || self.previous == Some(room) {
                    break;
                }
                // If the piece does not fit, the next one in the list gets its turn right away.
                if let Some(cell) = self.create(room, foot, facing, depth) {
                    self.options[i].placed += 1;
                    self.previous = Some(room);
                    if !self.options[i].is_left() {
                        self.options.remove(i);
                    }
                    return Some(cell);
                }
            }
        }
        self.create(Room::Filler, foot, facing, depth)
    }

    fn extend(&mut self, foot: BlockPos, facing: usize, depth: i32) {
        let start = self.cells[0].bounds.min;
        if depth > MAX_DEPTH || (foot.x - start.x).abs() > REACH || (foot.z - start.z).abs() > REACH {
            return;
        }
        if let Some(cell) = self.choose(foot, facing, depth + 1) {
            self.pending.push(self.cells.len());
            self.cells.push(cell);
        }
    }

    /// Attaches new pieces to the exits of a piece.
    fn grow(&mut self, index: usize) {
        let Cell { room, bounds, facing, ways, depth, .. } = self.cells[index];
        let [left, right] = if axis(facing) == 1 { [WEST, EAST] } else { [NORTH, SOUTH] };
        let backward = matches!(facing, WEST | NORTH);
        let mut exit = |face: usize, along: i32, up: i32| self.extend(beyond(&bounds, face, along, up), face, depth);
        match room {
            Room::Straight => {
                exit(facing, 1, 1);
                for (bit, side) in [left, right].into_iter().enumerate() {
                    if ways >> bit & 1 != 0 {
                        exit(side, 2, 1);
                    }
                }
            }
            Room::Prison | Room::Flight | Room::Spiral | Room::ChestCorridor => exit(facing, 1, 1),
            Room::LeftTurn | Room::RightTurn => {
                let turns_left = matches!(facing, NORTH | EAST) == (room == Room::LeftTurn);
                exit(if turns_left { left } else { right }, 1, 1);
            }
            Room::Crossing => {
                exit(facing, 4, 1);
                exit(left, 4, 1);
                exit(right, 4, 1);
            }
            Room::FiveWays => {
                let (low, high) = if backward { (5, 3) } else { (3, 5) };
                exit(facing, 5, 1);
                for (bit, side, along, up) in
                    [(0, left, 1, low), (1, left, 7, high), (2, right, 1, low), (3, right, 7, high)]
                {
                    if ways >> bit & 1 != 0 {
                        exit(side, along, up);
                    }
                }
            }
            Room::Library | Room::Portal | Room::Filler => {}
        }
    }
}

pub struct Stronghold(Arc<Masonry>);

impl Stronghold {
    pub fn new(data: &GameData) -> Result<Self> {
        Masonry::new(data).map(|masonry| Self(Arc::new(masonry)))
    }
}

impl Plan for Stronghold {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        if !site.suits(site.corner(0)) {
            return Vec::new();
        }
        // Without a portal room everything starts over.
        for attempt in 0.. {
            let mut random = origin_random(site.world.seed.wrapping_add(attempt), site.x, site.z);
            let facing = *random.pick(&HORIZONTAL);
            let bounds = facing_box(site.corner(64).offset(2, 0, 2), facing, [5, 11, 5]);
            let start = Cell { room: Room::Spiral, bounds, facing, door: Door::Opening, ways: 0, depth: 0 };
            let options = ROOMS.map(|(room, weight, limit)| Choice { room, weight, limit, placed: 0 });
            let mut maze = Maze {
                random: &mut random,
                cells: vec![start],
                pending: Vec::new(),
                options: options.into(),
                previous: None,
                imposed: Some(Room::FiveWays),
            };
            maze.grow(0);
            while !maze.pending.is_empty() {
                let next = maze.random.below(maze.pending.len() as i32) as usize;
                let next = maze.pending.remove(next);
                maze.grow(next);
            }
            let cells = maze.cells;
            if !cells.iter().any(|cell| cell.room == Room::Portal) {
                continue;
            }
            let whole = cells.iter().fold(cells[0].bounds, |all, cell| all.joined(&cell.bounds));
            let up = sink(&whole, &mut random);
            let pieces = cells.into_iter().map(|cell| {
                let bounds = cell.bounds.at_height(cell.bounds.min.y + up);
                Piece::new(bounds, CellPart(self.0.clone(), cell))
            });
            return pieces.collect();
        }
        Vec::new()
    }
}

struct Masonry {
    bricks: u16,
    cave_air: u16,
    cobweb: u16,
    torches: [u16; 2],
    /// Portal frames per facing direction without and with an eye
    frames: [[u16; 2]; 4],
    portal: u16,
    straight: Drawing,
    prison: Drawing,
    turn: Drawing,
    crossing: Drawing,
    furniture: [Drawing; 3],
    flight: Drawing,
    flight_steps: Drawing,
    spiral: Drawing,
    spiral_steps: Drawing,
    five_ways: Drawing,
    five_ways_inside: Drawing,
    cells: Drawing,
    corridor_inside: Drawing,
    low_library: Drawing,
    high_library: Drawing,
    shelves: Drawing,
    gallery_shelves: Drawing,
    gallery: Drawing,
    portal_room: Drawing,
    portal_inside: Drawing,
    wood_door: Drawing,
    grate: Drawing,
    iron_door: Drawing,
}

const NAMES: [(&str, &str); 16] = [
    ("air", "cave_air"),
    ("brick", "stone_bricks"),
    ("slab", "smooth_stone_slab"),
    ("step", "stone_brick_slab"),
    ("bars_ns", "iron_bars[north=true,south=true]"),
    ("bars_we", "iron_bars[west=true,east=true]"),
    ("plank", "oak_planks"),
    ("rock", "cobblestone"),
    ("fence_ns", "oak_fence[north=true,south=true]"),
    ("fence_we", "oak_fence[west=true,east=true]"),
    ("fence_e", "oak_fence[east=true]"),
    ("fence_w", "oak_fence[west=true]"),
    ("fence_all", "oak_fence[north=true,south=true,west=true,east=true]"),
    ("torch_n", "wall_torch[facing=north]"),
    ("torch_s", "wall_torch[facing=south]"),
    ("stairs", "stone_brick_stairs[facing=north]"),
];

const PRISON: &str = "
    1 1 10 3 3 10 air; 4 1 1 4 3 1 #; 4 1 3 4 3 3 #; 4 1 7 4 3 7 #; 4 1 9 4 3 9 #
    4 1 4 bars_ns; 4 1 5 iron_bars[north=true,south=true,east=true]; 4 1 6 bars_ns
    5 1 5 bars_we; 6 1 5 bars_we; 7 1 5 bars_we
    4 2 4 bars_ns; 4 2 5 iron_bars[north=true,south=true,east=true]; 4 2 6 bars_ns
    5 2 5 bars_we; 6 2 5 bars_we; 7 2 5 bars_we
    4 3 4 bars_ns; 4 3 5 iron_bars[north=true,south=true,east=true]; 4 3 6 bars_ns
    5 3 5 bars_we; 6 3 5 bars_we; 7 3 5 bars_we
    4 3 2 bars_ns; 4 3 8 bars_ns
    4 1 2 iron_door[facing=west]; 4 2 2 iron_door[facing=west,half=upper]
    4 1 8 iron_door[facing=west]; 4 2 8 iron_door[facing=west,half=upper]";
const PILLAR: &str = "
    5 1 5 brick; 5 2 5 brick; 5 3 5 brick
    4 3 5 wall_torch[facing=west]; 6 3 5 wall_torch[facing=east]; 5 3 4 torch_s; 5 3 6 torch_n
    4 1 4 slab; 4 1 5 slab; 4 1 6 slab; 6 1 4 slab; 6 1 5 slab; 6 1 6 slab; 5 1 4 slab; 5 1 6 slab";
const FOUNTAIN: &str = "
    3 1 3 brick; 7 1 3 brick; 3 1 3 brick; 3 1 7 brick; 3 1 4 brick; 7 1 4 brick; 4 1 3 brick; 4 1 7 brick
    3 1 5 brick; 7 1 5 brick; 5 1 3 brick; 5 1 7 brick; 3 1 6 brick; 7 1 6 brick; 6 1 3 brick; 6 1 7 brick
    3 1 7 brick; 7 1 7 brick; 7 1 3 brick; 7 1 7 brick
    5 1 5 brick; 5 2 5 brick; 5 3 5 brick; 5 4 5 water";
const STORE_WALLS: &str = "
    5 1 4 rock; 5 1 6 rock; 5 3 4 rock; 5 3 6 rock; 4 1 5 rock; 6 1 5 rock; 4 3 5 rock; 6 3 5 rock";
const SPIRAL_STEPS: &str = "
    2 6 1 brick; 1 5 1 brick; 1 6 1 slab; 1 5 2 brick; 1 4 3 brick; 1 5 3 slab; 2 4 3 brick; 3 3 3 brick
    3 4 3 slab; 3 3 2 brick; 3 2 1 brick; 3 3 1 slab; 2 2 1 brick; 1 1 1 brick; 1 2 1 slab; 1 1 2 brick; 1 1 3 slab";
const FIVE_WAYS: &str = "
    5 1 10 7 3 10 air; 1 2 1 8 2 6 #; 4 1 5 4 4 9 #; 8 1 5 8 4 9 #; 1 4 7 3 4 9 #; 1 3 5 3 3 6 #
    1 3 4 3 3 4 slab; 1 4 6 3 4 6 slab; 5 1 7 7 1 8 #; 5 1 9 7 1 9 slab; 5 2 7 7 2 7 slab
    4 5 7 4 5 9 slab; 8 5 7 8 5 9 slab; 5 5 7 7 5 9 smooth_stone_slab[type=double]; 6 5 6 torch_s";
const CORRIDOR: &str = "
    3 1 2 3 1 4 brick; 3 1 1 step; 3 1 5 step; 3 2 2 step; 3 2 4 step; 2 1 2 step; 2 1 3 step; 2 1 4 step";
const GALLERY: &str = "
    1 5 1 3 5 13 plank; 10 5 1 12 5 13 plank; 4 5 1 9 5 2 plank; 4 5 12 9 5 13 plank
    9 5 11 plank; 8 5 11 plank; 9 5 10 plank
    3 6 3 3 6 11 fence_ns; 10 6 3 10 6 9 fence_ns; 4 6 2 9 6 2 fence_we; 4 6 12 7 6 12 fence_we
    3 6 2 oak_fence[north=true,east=true]; 3 6 12 oak_fence[south=true,east=true]; 10 6 2 oak_fence[north=true,west=true]
    8 6 12 oak_fence[south=true,west=true]; 8 6 11 oak_fence[north=true,east=true]
    9 6 11 oak_fence[south=true,west=true]; 9 6 10 oak_fence[north=true,east=true]
    10 6 10 oak_fence[south=true,west=true]
    10 1 13 10 7 13 ladder[facing=south]
    6 9 7 fence_e; 7 9 7 fence_w; 6 8 7 fence_e; 7 8 7 fence_w; 6 7 7 fence_all; 7 7 7 fence_all
    5 7 7 fence_e; 8 7 7 fence_w
    6 7 6 oak_fence[east=true,north=true]; 6 7 8 oak_fence[east=true,south=true]
    7 7 6 oak_fence[west=true,north=true]; 7 7 8 oak_fence[west=true,south=true]
    5 8 7 torch; 8 8 7 torch; 6 8 6 torch; 6 8 8 torch; 7 8 6 torch; 7 8 8 torch";
const PORTAL_ROOM: &str = "
    1 6 1 1 6 14 #; 9 6 1 9 6 14 #; 2 6 1 8 6 2 #; 2 6 14 8 6 14 #; 1 1 1 2 1 4 #; 8 1 1 9 1 4 #
    1 1 1 1 1 3 lava; 9 1 1 9 1 3 lava; 3 1 8 7 1 12 #; 4 1 9 6 1 11 lava
    0 3 3 0 4 3 bars_ns; 10 3 3 10 4 3 bars_ns; 0 3 5 0 4 5 bars_ns; 10 3 5 10 4 5 bars_ns
    0 3 7 0 4 7 bars_ns; 10 3 7 10 4 7 bars_ns; 0 3 9 0 4 9 bars_ns; 10 3 9 10 4 9 bars_ns
    0 3 11 0 4 11 bars_ns; 10 3 11 10 4 11 bars_ns; 0 3 13 0 4 13 bars_ns; 10 3 13 10 4 13 bars_ns
    2 3 15 2 4 15 bars_we; 4 3 15 4 4 15 bars_we; 6 3 15 6 4 15 bars_we; 8 3 15 8 4 15 bars_we
    4 1 5 6 1 7 #; 4 2 6 6 2 7 #; 4 3 7 6 3 7 #
    4 1 4 stairs; 4 2 5 stairs; 4 3 6 stairs; 5 1 4 stairs; 5 2 5 stairs; 5 3 6 stairs
    6 1 4 stairs; 6 2 5 stairs; 6 3 6 stairs";
const WOOD_DOOR: &str = "
    0 0 0 brick; 0 1 0 brick; 0 2 0 brick; 1 2 0 brick; 2 2 0 brick; 2 1 0 brick; 2 0 0 brick
    1 0 0 oak_door; 1 1 0 oak_door[half=upper]";
const IRON_DOOR: &str = "
    0 0 0 brick; 0 1 0 brick; 0 2 0 brick; 1 2 0 brick; 2 2 0 brick; 2 1 0 brick; 2 0 0 brick
    1 0 0 iron_door; 1 1 0 iron_door[half=upper]
    2 1 1 stone_button[facing=north]; 2 1 -1 stone_button[facing=south]";
const GRATE: &str = "
    1 0 0 air; 1 1 0 air; 0 0 0 iron_bars[west=true]; 0 1 0 iron_bars[west=true]
    0 2 0 bars_we; 1 2 0 bars_we; 2 2 0 bars_we; 2 1 0 iron_bars[east=true]; 2 0 0 iron_bars[east=true]";

/// Storeroom with an intermediate floor.
fn store() -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for i in 1..=9 {
        _ = writeln!(out, "1 3 {i} rock; 9 3 {i} rock");
    }
    for i in 1..=9 {
        _ = writeln!(out, "{i} 3 1 rock; {i} 3 9 rock");
    }
    out.push_str(STORE_WALLS);
    for y in 1..=3 {
        _ = writeln!(out, "\n4 {y} 4 rock; 6 {y} 4 rock; 4 {y} 6 rock; 6 {y} 6 rock");
    }
    out.push_str("5 3 5 wall_torch\n");
    for z in 2..=8 {
        let last = if (4..=6).contains(&z) { 3 } else { 6 };
        _ = writeln!(out, "2 3 {z} {last} 3 {z} plank; 7 3 {z} 8 3 {z} plank");
    }
    out.push_str("9 1 3 9 3 3 ladder[facing=west]");
    out
}

/// Shelves along both walls, on the gallery the same once more.
fn shelves(tall: bool) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for z in 1..=13 {
        let post = (z - 1) % 4 == 0;
        let block = if post { "plank" } else { "bookshelf" };
        _ = writeln!(out, "1 1 {z} 1 4 {z} {block}; 12 1 {z} 12 4 {z} {block}");
        if post {
            _ = writeln!(out, "2 3 {z} wall_torch[facing=east]; 11 3 {z} wall_torch[facing=west]");
        }
        if tall {
            _ = writeln!(out, "1 6 {z} 1 9 {z} {block}; 12 6 {z} 12 9 {z} {block}");
        }
    }
    for z in (3..12).step_by(2) {
        _ = writeln!(out, "3 1 {z} 4 3 {z} bookshelf; 6 1 {z} 7 3 {z} bookshelf; 9 1 {z} 10 3 {z} bookshelf");
    }
    out
}

fn flight() -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for i in 0..6 {
        let (y, z) = (6 - i, 1 + i);
        _ = writeln!(out, "1 {y} {z} 3 {y} {z} cobblestone_stairs[facing=south]");
        if i < 5 {
            _ = writeln!(out, "1 {0} {z} 3 {0} {z} brick", y - 1);
        }
    }
    out
}

impl Masonry {
    fn new(data: &GameData) -> Result<Self> {
        let draw = |text: &str| Drawing::with_names(data, &NAMES, text);
        let block = |name: &str| state(data, name);
        let frame = |facing: &str| -> Result<[u16; 2]> {
            let frame = |eye: bool| block(&format!("end_portal_frame[facing={facing},eye={eye}]"));
            Ok([frame(false)?, frame(true)?])
        };
        Ok(Self {
            bricks: block("stone_bricks")?,
            cave_air: block("cave_air")?,
            cobweb: block("cobweb")?,
            torches: [block("wall_torch[facing=east]")?, block("wall_torch[facing=west]")?],
            frames: [frame("north")?, frame("south")?, frame("east")?, frame("west")?],
            portal: block("end_portal")?,
            straight: draw("~0 0 0 4 4 6 # air")?,
            prison: draw("~0 0 0 8 4 10 # air")?,
            turn: draw("~0 0 0 4 4 4 # air")?,
            crossing: draw("~0 0 0 10 6 10 # air")?,
            furniture: [draw(PILLAR)?, draw(FOUNTAIN)?, draw(&store())?],
            flight: draw("~0 0 0 4 10 7 # air")?,
            flight_steps: draw(&flight())?,
            spiral: draw("~0 0 0 4 10 4 # air")?,
            spiral_steps: draw(SPIRAL_STEPS)?,
            five_ways: draw("~0 0 0 9 8 10 # air")?,
            five_ways_inside: draw(FIVE_WAYS)?,
            cells: draw(PRISON)?,
            corridor_inside: draw(CORRIDOR)?,
            low_library: draw("~0 0 0 13 5 14 # air")?,
            high_library: draw("~0 0 0 13 10 14 # air")?,
            shelves: draw(&shelves(false))?,
            gallery_shelves: draw(&shelves(true))?,
            gallery: draw(GALLERY)?,
            portal_room: draw("0 0 0 10 7 15 # air")?,
            portal_inside: draw(PORTAL_ROOM)?,
            wood_door: draw(WOOD_DOOR)?,
            grate: draw(GRATE)?,
            iron_door: draw(IRON_DOOR)?,
        })
    }
}

struct CellPart(Arc<Masonry>, Cell);

impl CellPart {
    fn door(&self, frame: &mut Frame<'_, '_, '_>, random: &mut Random, door: Door, [x, y, z]: [i32; 3]) {
        let drawing = match door {
            Door::Opening => return frame.fill([x, y, z, x + 2, y + 2, z], self.0.cave_air),
            Door::Wood => &self.0.wood_door,
            Door::Grate => &self.0.grate,
            Door::Iron => &self.0.iron_door,
        };
        frame.draw_at(drawing, [x, y, z], random);
    }
}

impl Part for CellPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let bounds = works.bounds;
        let (parts, cell) = (&*self.0, &self.1);
        let frame = &mut Frame::new(works, bounds, Some(cell.facing));
        let air = parts.cave_air;
        let way = |bit: u8| cell.ways >> bit & 1 != 0;
        match cell.room {
            Room::Straight => {
                frame.draw(&parts.straight, random);
                self.door(frame, random, cell.door, [1, 1, 0]);
                self.door(frame, random, Door::Opening, [1, 1, 6]);
                for z in [1, 5] {
                    frame.maybe(random, 0.1, parts.torches[0], 1, 2, z);
                    frame.maybe(random, 0.1, parts.torches[1], 3, 2, z);
                }
                for (bit, x) in [(0, 0), (1, 4)] {
                    if way(bit) {
                        frame.fill([x, 1, 2, x, 3, 4], air);
                    }
                }
            }
            Room::Prison => {
                frame.draw(&parts.prison, random);
                self.door(frame, random, cell.door, [1, 1, 0]);
                frame.draw(&parts.cells, random);
            }
            Room::LeftTurn | Room::RightTurn => {
                frame.draw(&parts.turn, random);
                self.door(frame, random, cell.door, [1, 1, 0]);
                let near = matches!(cell.facing, NORTH | EAST) == (cell.room == Room::LeftTurn);
                let x = if near { 0 } else { 4 };
                frame.fill([x, 1, 1, x, 3, 3], air);
            }
            Room::Crossing => {
                frame.draw(&parts.crossing, random);
                self.door(frame, random, cell.door, [4, 1, 0]);
                frame.fill([4, 1, 10, 6, 3, 10], air);
                frame.fill([0, 1, 4, 0, 3, 6], air);
                frame.fill([10, 1, 4, 10, 3, 6], air);
                if let Some(furniture) = parts.furniture.get(usize::from(cell.ways)) {
                    frame.draw(furniture, random);
                }
                if cell.ways == 2 {
                    frame.chest(random, 3, 4, 8, "chests/stronghold_crossing");
                }
            }
            Room::Flight => {
                frame.draw(&parts.flight, random);
                self.door(frame, random, cell.door, [1, 7, 0]);
                self.door(frame, random, Door::Opening, [1, 1, 7]);
                frame.draw(&parts.flight_steps, random);
            }
            Room::Spiral => {
                frame.draw(&parts.spiral, random);
                self.door(frame, random, cell.door, [1, 7, 0]);
                self.door(frame, random, Door::Opening, [1, 1, 4]);
                frame.draw(&parts.spiral_steps, random);
            }
            Room::FiveWays => {
                frame.draw(&parts.five_ways, random);
                self.door(frame, random, cell.door, [4, 3, 0]);
                for (bit, area) in
                    [(0, [0, 3, 1, 0, 5, 3]), (2, [9, 3, 1, 9, 5, 3]), (1, [0, 5, 7, 0, 7, 9]), (3, [9, 5, 7, 9, 7, 9])]
                {
                    if way(bit) {
                        frame.fill(area, air);
                    }
                }
                frame.draw(&parts.five_ways_inside, random);
            }
            Room::ChestCorridor => {
                frame.draw(&parts.straight, random);
                self.door(frame, random, cell.door, [1, 1, 0]);
                self.door(frame, random, Door::Opening, [1, 1, 6]);
                frame.draw(&parts.corridor_inside, random);
                frame.chest(random, 3, 2, 3, "chests/stronghold_corridor");
            }
            Room::Library => {
                let tall = bounds.size()[1] > 6;
                frame.draw(if tall { &parts.high_library } else { &parts.low_library }, random);
                self.door(frame, random, cell.door, [4, 1, 0]);
                frame.sprinkle(random, 0.07, [2, 1, 1, 11, 4, 13], parts.cobweb, false);
                frame.draw(if tall { &parts.gallery_shelves } else { &parts.shelves }, random);
                if tall {
                    frame.draw(&parts.gallery, random);
                }
                frame.chest(random, 3, 3, 5, "chests/stronghold_library");
                if tall {
                    frame.set(air, 12, 9, 1);
                    frame.chest(random, 12, 8, 1, "chests/stronghold_library");
                }
            }
            Room::Portal => self.portal(frame, random),
            Room::Filler => {
                let [w, _, d] = bounds.size();
                for z in 0..if axis(cell.facing) == 1 { d } else { w } {
                    frame.fill([0, 0, z, 4, 0, z], parts.bricks);
                    for y in 1..=3 {
                        frame.set(parts.bricks, 0, y, z);
                        frame.fill([1, y, z, 3, y, z], air);
                        frame.set(parts.bricks, 4, y, z);
                    }
                    frame.fill([0, 4, z, 4, 4, z], parts.bricks);
                }
            }
        }
    }
}

impl CellPart {
    fn portal(&self, frame: &mut Frame<'_, '_, '_>, random: &mut Random) {
        let parts = &*self.0;
        frame.draw(&parts.portal_room, random);
        self.door(frame, random, Door::Grate, [4, 1, 0]);
        frame.draw(&parts.portal_inside, random);
        let eyes = [(); 12].map(|()| random.f32() > 0.9);
        for (i, eye) in eyes.into_iter().enumerate() {
            let along = i as i32 % 3;
            let (x, z) = [(4 + along, 8), (4 + along, 12), (3, 9 + along), (7, 9 + along)][i / 3];
            frame.set(parts.frames[i / 3][usize::from(eye)], x, 3, z);
        }
        if eyes == [true; 12] {
            for z in 9..=11 {
                frame.fill([4, 3, z, 6, 3, z], parts.portal);
            }
        }
        let p = frame.at(5, 3, 6);
        if frame.inside(p) {
            let region = &mut *frame.works.region;
            region.set(p, region.tables.blocks.spawner);
            region.furnish(p, spawner("silverfish"));
        }
    }
}
