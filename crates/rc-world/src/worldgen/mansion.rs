//! Woodland mansions: a random floor plan on three floors, assembled from templates.

use std::sync::Arc;

use rc_data::GameData;
use rc_protocol::BlockPos;
use rustc_hash::FxHashMap;

use super::MIN_Y;
use super::cells::Bounds;
use super::proto::RAW_SURFACE;
use super::random::{Random, position_seed};
use super::relic::{cast, settle_in, state};
use super::shape::{DOWN, EAST, FACES, HORIZONTAL, NORTH, SOUTH, UP, WEST, clockwise, counterclockwise, opposite};
use super::stone::sealed;
use super::structure::{Model, Part, Piece, Plan, Site, Works};
use super::template::{Pose, Processor, Settings, Turn};
use super::turn::Flip;

type Result<T> = std::result::Result<T, String>;

const SIZE: i32 = 11;
/// Grid cell of the entrance
const DOOR: [i32; 2] = [7, 4];

// What lies on a cell of the floor plan
const FREE: i32 = 0;
const CORRIDOR: i32 = 1;
const ROOM: i32 = 2;
const START: i32 = 3;
const BLOCKED: i32 = 5;

// Which room a cell belongs to: the number at the bottom, size and flags above it
const NUMBER: i32 = 0xFFFF;
const SINGLE: i32 = 1 << 16;
const DOUBLE: i32 = 1 << 17;
const QUAD: i32 = 1 << 18;
const KIND: i32 = 0xF << 16;
const ORIGIN: i32 = 1 << 20;
const ENTRANCE: i32 = 1 << 21;
const STAIRS: i32 = 1 << 22;
const OPEN: i32 = 1 << 23;

pub struct Mansion {
    models: FxHashMap<Box<str>, Arc<Model>>,
    rules: Arc<Processor>,
    chest: u16,
    cobblestone: u16,
}

impl Mansion {
    pub fn new(data: &'static GameData) -> Result<Self> {
        let names = data.worldgen.templates.keys().filter_map(|name| name.strip_prefix("woodland_mansion/"));
        let model = |name: &str| (name.into(), Arc::new(Model::new(data, &format!("woodland_mansion/{name}"))));
        Ok(Self {
            models: names.map(model).collect(),
            rules: Arc::new(Processor::ignore(data, &["structure_block"])),
            chest: state(data, "chest")?,
            cobblestone: state(data, "cobblestone")?,
        })
    }
}

impl Plan for Mansion {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        let p = site.corner(0).offset(7, 0, 7);
        let turn = *site.random.pick(&Turn::ALL);
        let [dx, dz] = [[5, 5], [-5, 5], [-5, -5], [5, -5]][turn.quarters()];
        let ground = site.corners(RAW_SURFACE, p.x, p.z, dx, dz).into_iter().min().unwrap_or(MIN_Y);
        let origin = BlockPos::new(p.x, ground, p.z);
        if ground < 60 || !site.suits(origin) {
            return Vec::new();
        }
        let house = House::new(&mut site.random);
        let mut builder = Builder { mansion: self, random: &mut site.random, pieces: Vec::new(), turn, origin };
        builder.assemble(&house);
        let mut pieces = builder.pieces;
        let rooms: Vec<Bounds> = pieces.iter().map(|piece| piece.bounds).collect();
        if let Some(whole) = rooms.iter().copied().reduce(|a, b| a.joined(&b)) {
            pieces.push(Piece::new(whole, Footing { rooms, cobblestone: self.cobblestone }));
        }
        pieces
    }
}

// --- Floor plan

#[derive(Clone)]
struct Grid([[i32; SIZE as usize]; SIZE as usize]);

impl Grid {
    const fn new() -> Self {
        Self([[FREE; SIZE as usize]; SIZE as usize])
    }

    /// Outside everything is blocked.
    fn get(&self, x: i32, y: i32) -> i32 {
        let inside = (0..SIZE).contains(&x) && (0..SIZE).contains(&y);
        if inside { self.0[x as usize][y as usize] } else { BLOCKED }
    }

    fn set(&mut self, x: i32, y: i32, value: i32) {
        if (0..SIZE).contains(&x) && (0..SIZE).contains(&y) {
            self.0[x as usize][y as usize] = value;
        }
    }

    fn fill(&mut self, [x0, y0, x1, y1]: [i32; 4], value: i32) {
        for (x, y) in (y0..=y1).flat_map(|y| (x0..=x1).map(move |x| (x, y))) {
            self.set(x, y, value);
        }
    }

    fn claim(&mut self, x: i32, y: i32, value: i32) {
        if self.get(x, y) == FREE {
            self.set(x, y, value);
        }
    }

    fn is_house(&self, x: i32, y: i32) -> bool {
        (CORRIDOR..BLOCKED).contains(&self.get(x, y))
    }

    fn touches(&self, x: i32, y: i32, value: i32) -> bool {
        HORIZONTAL.iter().any(|face| {
            let (x, y) = ahead(x, y, *face, 1);
            self.get(x, y) == value
        })
    }

    /// Drives a corridor forward that leaves room for rooms next to it.
    fn dig(&mut self, random: &mut Random, x: i32, y: i32, heading: usize, depth: i32) {
        if depth <= 0 {
            return;
        }
        self.set(x, y, CORRIDOR);
        let (nx, ny) = ahead(x, y, heading, 1);
        self.claim(nx, ny, CORRIDOR);
        for _ in 0..8 {
            let face = [SOUTH, WEST, NORTH, EAST][random.below(4) as usize];
            if face == opposite(heading) || face == EAST && random.coin() {
                continue;
            }
            let ([ax, ay], [bx, by]) =
                (<[i32; 2]>::from(ahead(nx, ny, face, 1)), <[i32; 2]>::from(ahead(nx, ny, face, 2)));
            if self.get(ax, ay) == FREE && self.get(bx, by) == FREE {
                self.dig(random, ax, ay, face, depth - 1);
                break;
            }
        }
        let sides = [clockwise(heading), counterclockwise(heading)];
        let places = [
            ahead(x, y, sides[0], 1),
            ahead(x, y, sides[1], 1),
            ahead(nx, ny, sides[0], 1),
            ahead(nx, ny, sides[1], 1),
        ];
        let far = [ahead(x, y, heading, 2), ahead(x, y, sides[0], 2), ahead(x, y, sides[1], 2)];
        for (x, y) in places.into_iter().chain(far) {
            self.claim(x, y, ROOM);
        }
    }

    /// Fills gaps at the edge until nothing more is added.
    fn smooth(&mut self) {
        loop {
            let mut touched = false;
            for (x, y) in cells() {
                if self.get(x, y) != FREE {
                    continue;
                }
                let count =
                    |near: [(i32, i32); 4]| near.iter().filter(|(dx, dy)| self.is_house(x + dx, y + dy)).count();
                let straight = count([(1, 0), (-1, 0), (0, 1), (0, -1)]);
                if straight >= 3 || straight == 2 && count([(1, 1), (-1, 1), (1, -1), (-1, -1)]) <= 1 {
                    self.set(x, y, ROOM);
                    touched = true;
                }
            }
            if !touched {
                break;
            }
        }
    }
}

const fn ahead(x: i32, y: i32, face: usize, by: i32) -> (i32, i32) {
    let p = BlockPos::new(x, 0, y).steps(face, by);
    (p.x, p.z)
}

/// All cells, row by row.
fn cells() -> impl Iterator<Item = (i32, i32)> {
    (0..SIZE).flat_map(|y| (0..SIZE).map(move |x| (x, y)))
}

struct House {
    base: Grid,
    attic: Grid,
    rooms: [Grid; 3],
}

impl House {
    fn new(random: &mut Random) -> Self {
        let [x, y] = DOOR;
        let mut base = Grid::new();
        base.fill([x, y, x + 1, y + 1], START);
        base.fill([x - 1, y, x - 1, y + 1], ROOM);
        base.fill([x + 2, y - 2, x + 3, y + 3], BLOCKED);
        base.fill([x + 1, y - 2, x + 1, y - 1], CORRIDOR);
        base.fill([x + 1, y + 2, x + 1, y + 3], CORRIDOR);
        base.set(x - 1, y - 1, CORRIDOR);
        base.set(x - 1, y + 2, CORRIDOR);
        base.fill([0, 0, SIZE, 1], BLOCKED);
        base.fill([0, 9, SIZE, SIZE], BLOCKED);
        for (x, y, depth) in [(x, y - 2, 6), (x, y + 3, 6), (x - 2, y - 1, 3), (x - 2, y + 2, 3)] {
            base.dig(random, x, y, WEST, depth);
        }
        base.smooth();
        let mut rooms = [Grid::new(), Grid::new(), Grid::new()];
        for floor in &mut rooms[..2] {
            Self::divide(random, &base, floor);
        }
        for floor in &mut rooms[..2] {
            floor.fill([x + 1, y, x + 1, y + 1], OPEN);
        }
        let mut house = Self { base, attic: Grid::new(), rooms };
        house.raise_attic(random);
        Self::divide(random, &house.attic, &mut house.rooms[2]);
        house
    }

    fn is_room(&self, floor: usize, x: i32, y: i32, number: i32) -> bool {
        self.rooms[floor].get(x, y) & NUMBER == number
    }

    /// Direction in which the second half of a room lies.
    fn partner(&self, floor: usize, x: i32, y: i32, number: i32) -> Option<usize> {
        HORIZONTAL.into_iter().find(|face| {
            let (x, y) = ahead(x, y, *face, 1);
            self.is_room(floor, x, y, number)
        })
    }

    fn raise_attic(&mut self, random: &mut Random) {
        let has_stairwell = |(x, y): &(i32, i32)| {
            let room = self.rooms[1].get(*x, *y);
            room & KIND == DOUBLE && room & ENTRANCE != 0
        };
        let options: Vec<(i32, i32)> = cells().filter(has_stairwell).collect();
        let whole = [0, 0, SIZE, SIZE];
        if options.is_empty() {
            self.attic.fill(whole, BLOCKED);
            return;
        }
        let (x, y) = *random.pick(&options);
        let room = self.rooms[1].get(x, y);
        self.rooms[1].set(x, y, room | STAIRS);
        let end = self.partner(1, x, y, room & NUMBER).map_or((x, y), |face| ahead(x, y, face, 1));
        for (cx, cy) in cells() {
            if !self.base.is_house(cx, cy) {
                self.attic.set(cx, cy, BLOCKED);
            } else if (cx, cy) == (x, y) {
                self.attic.set(cx, cy, START);
            } else if (cx, cy) == end {
                self.attic.set(cx, cy, START);
                self.rooms[2].set(cx, cy, OPEN);
            }
        }
        let ways: Vec<(usize, (i32, i32))> = HORIZONTAL.map(|face| (face, ahead(end.0, end.1, face, 1))).into();
        let ways: Vec<_> = ways.into_iter().filter(|(_, (x, y))| self.attic.get(*x, *y) == FREE).collect();
        if ways.is_empty() {
            self.attic.fill(whole, BLOCKED);
            self.rooms[1].set(x, y, room);
            return;
        }
        let (face, (x, y)) = *random.pick(&ways);
        self.attic.dig(random, x, y, face, 4);
        self.attic.smooth();
    }

    /// Divides the free cells into rooms and gives each one a door to the corridor.
    fn divide(random: &mut Random, plan: &Grid, rooms: &mut Grid) {
        let mut places: Vec<(i32, i32)> = cells().filter(|(x, y)| plan.get(*x, *y) == ROOM).collect();
        random.shuffle(&mut places);
        let mut number = 10;
        for (x, y) in places {
            if rooms.get(x, y) != FREE {
                continue;
            }
            let free = |dx: i32, dy: i32| rooms.get(x + dx, y + dy) == FREE && plan.get(x + dx, y + dy) == ROOM;
            let square = |(dx, dy): &(i32, i32)| free(*dx, 0) && free(0, *dy) && free(*dx, *dy);
            let (dx, dy, kind) = if let Some((dx, dy)) = [(1, 1), (-1, 1), (-1, -1)].into_iter().find(square) {
                (dx, dy, QUAD)
            } else if let Some((dx, dy)) =
                [(1, 0), (0, 1), (-1, 0), (0, -1)].into_iter().find(|(dx, dy)| free(*dx, *dy))
            {
                (dx, dy, DOUBLE)
            } else {
                (0, 0, SINGLE)
            };
            let ([x0, x1], [y0, y1]) = ([x.min(x + dx), x.max(x + dx)], [y.min(y + dy), y.max(y + dy)]);
            let mut door = (if random.coin() { x0 } else { x1 }, if random.coin() { y0 } else { y1 });
            let (across, along) = (x0 + x1 - door.0, y0 + y1 - door.1);
            // Opposite, then next to it, then the last corner
            let corners = [door, (across, along), (across, door.1), (door.0, along)];
            let found = corners.into_iter().find(|(x, y)| plan.touches(*x, *y, CORRIDOR));
            let entrance = if found.is_some() { ENTRANCE } else { 0 };
            door = found.unwrap_or((x0, y0));
            for (x, y) in (y0..=y1).flat_map(|y| (x0..=x1).map(move |x| (x, y))) {
                let own = if (x, y) == door { ORIGIN | entrance } else { 0 };
                rooms.set(x, y, own | kind | number);
            }
            number += 1;
        }
    }
}

// --- Assembly

struct Builder<'a> {
    mansion: &'a Mansion,
    random: &'a mut Random,
    pieces: Vec<Piece>,
    turn: Turn,
    origin: BlockPos,
}

/// Pen that runs along the outer wall.
#[derive(Clone, Copy)]
struct Pen {
    p: BlockPos,
    turn: Turn,
    wall: &'static str,
}

impl Pen {
    fn shift(&mut self, east: i32, south: i32) {
        self.p = shifted(self.p, self.turn, east, south);
    }
}

fn shifted(p: BlockPos, turn: Turn, east: i32, south: i32) -> BlockPos {
    p.steps(turn.face(EAST), east).steps(turn.face(SOUTH), south)
}

impl Builder<'_> {
    fn add(&mut self, name: &str, p: BlockPos, turn: Turn, flip: Flip) {
        let Some(model) = self.mansion.models.get(name) else { return };
        let pose = Pose { flip, turn, pivot: [0, 0] };
        let bounds = model.get().bounds(p, &pose);
        let (rules, chest) = (self.mansion.rules.clone(), self.mansion.chest);
        self.pieces.push(Piece::new(bounds, MansionPart { model: model.clone(), rules, chest, p, pose }));
    }

    /// Places a template relative to a position, rotated with respect to the whole house.
    fn put(&mut self, name: &str, p: BlockPos, [east, south]: [i32; 2], turn: Turn) {
        let p = shifted(p, self.turn, east, south);
        self.add(name, p, self.turn.then(turn), Flip::None);
    }

    /// Corner of a grid cell at this height.
    fn field(&self, x: i32, y: i32, up: i32) -> BlockPos {
        let [dx, dy] = DOOR;
        shifted(self.origin.offset(0, up, 0), self.turn, (x - dx - 1) * 8, 8 + (y - dy - 1) * 8)
    }

    fn assemble(&mut self, house: &House) {
        let [dx, dy] = DOOR;
        let mut pen = Pen { p: self.origin, turn: self.turn, wall: "wall_flat" };
        self.add("entrance", shifted(pen.p, pen.turn, -9, 0), pen.turn, Flip::None);
        pen.shift(0, 16);
        let mut upper = Pen { p: pen.p.offset(0, 8, 0), wall: "wall_window", ..pen };
        for pen in [&mut pen, &mut upper] {
            self.walk(pen, &house.base, [dx + 1, dy + 1], [dx + 1, dy]);
        }
        let corner = (0..SIZE).flat_map(|y| (0..SIZE).rev().map(move |x| (x, y)));
        if let Some((x, y)) = corner.into_iter().find(|(x, y)| house.attic.is_house(*x, *y)) {
            let p = shifted(pen.p.offset(0, 19, 0), self.turn, (x - dx - 1) * 8, 8 + (y - dy - 1) * 8);
            let mut pen = Pen { p, turn: pen.turn, wall: "wall_window" };
            self.wall(&mut pen);
            self.walk(&mut pen, &house.attic, [x, y], [x, y]);
        }
        self.roof(16, &house.base, Some(&house.attic));
        self.roof(27, &house.attic, None);
        for floor in 0..3 {
            self.corridors(house, floor);
            self.rooms(house, floor);
        }
    }

    fn wall(&mut self, pen: &mut Pen) {
        self.add(pen.wall, shifted(pen.p, pen.turn, 7, 0), pen.turn, Flip::None);
        pen.shift(0, 8);
    }

    /// Goes around the floor once.
    fn walk(&mut self, pen: &mut Pen, grid: &Grid, from: [i32; 2], to: [i32; 2]) {
        let [mut x, mut y] = from;
        let mut face = SOUTH;
        loop {
            let done = |x: i32, y: i32, face: usize| [x, y] == to && face == SOUTH;
            let (nx, ny) = ahead(x, y, face, 1);
            let (cx, cy) = ahead(nx, ny, counterclockwise(face), 1);
            if !grid.is_house(nx, ny) {
                pen.shift(0, -1);
                self.add("wall_corner", pen.p, pen.turn, Flip::None);
                pen.shift(6, -7);
                pen.turn = pen.turn.then(Turn::RIGHT);
                face = clockwise(face);
                if !done(x, y, face) {
                    self.wall(pen);
                }
            } else if grid.is_house(cx, cy) {
                pen.shift(8, 6);
                pen.turn = pen.turn.then(Turn::LEFT);
                (x, y) = (nx, ny);
                face = counterclockwise(face);
            } else {
                (x, y) = (nx, ny);
                if !done(x, y, face) {
                    self.wall(pen);
                }
            }
            if done(x, y, face) {
                break;
            }
        }
    }

    fn roof(&mut self, up: i32, grid: &Grid, above: Option<&Grid>) {
        const NONE: Turn = Turn::NONE;
        const RIGHT: Turn = Turn::RIGHT;
        const HALF: Turn = Turn::HALF;
        const LEFT: Turn = Turn::LEFT;
        let covered = |x: i32, y: i32| above.is_some_and(|above| above.is_house(x, y));
        let house = |x: i32, y: i32| grid.is_house(x, y);
        for (x, y) in cells().filter(|(x, y)| house(*x, *y) && !covered(*x, *y)) {
            let p = self.field(x, y, up);
            self.put("roof", p.offset(0, 3, 0), [0, 0], NONE);
            for (outside, by, turn) in [
                (!house(x + 1, y), [6, 0], NONE),
                (!house(x - 1, y), [0, 7], HALF),
                (!house(x, y - 1), [-1, 0], LEFT),
                (!house(x, y + 1), [6, 6], RIGHT),
            ] {
                if outside {
                    self.put("roof_front", p, by, turn);
                }
            }
        }
        for (x, y) in cells().filter(|(x, y)| house(*x, *y) && covered(*x, *y)) {
            let p = self.field(x, y, up);
            let [east, west, north, south] = [!house(x + 1, y), !house(x - 1, y), !house(x, y - 1), !house(x, y + 1)];
            for (outside, name, by, turn) in [
                (east, "small_wall", [7, 0], NONE),
                (west, "small_wall", [-1, 6], HALF),
                (north, "small_wall", [0, -1], LEFT),
                (south, "small_wall", [6, 7], RIGHT),
                (east && north, "small_wall_corner", [7, -2], NONE),
                (east && south, "small_wall_corner", [8, 7], RIGHT),
                (west && north, "small_wall_corner", [-2, -1], LEFT),
                (west && south, "small_wall_corner", [-1, 8], HALF),
            ] {
                if outside {
                    self.put(name, p, by, turn);
                }
            }
        }
        for (x, y) in cells().filter(|(x, y)| house(*x, *y) && !covered(*x, *y)) {
            let p = self.field(x, y, up);
            for (dx, dy, corner, corner_turn, inner, inner_turn) in [
                (1, 1, [6, 6], NONE, [6, 5], NONE),
                (1, -1, [6, 0], LEFT, [9, -2], RIGHT),
                (-1, 1, [0, 6], RIGHT, [-3, 8], LEFT),
                (-1, -1, [0, 0], HALF, [0, 1], HALF),
            ] {
                if house(x + dx, y) {
                    continue;
                }
                if !house(x, y + dy) {
                    self.put("roof_corner", p, corner, corner_turn);
                } else if house(x + dx, y + dy) {
                    self.put("roof_inner_corner", p, inner, inner_turn);
                }
            }
        }
    }

    fn corridors(&mut self, house: &House, floor: usize) {
        let (grid, rooms) = (if floor == 2 { &house.attic } else { &house.base }, &house.rooms[floor]);
        let carpets =
            if floor == 0 { ["carpet_south_1", "carpet_west_1"] } else { ["carpet_south_2", "carpet_west_2"] };
        for (x, y) in cells().filter(|(x, y)| grid.get(*x, *y) == CORRIDOR) {
            let p = self.field(x, y, STOREYS[floor]);
            self.put("corridor_floor", p, [0, 0], Turn::NONE);
            for (dx, dy, name, by, up) in [
                (0, -1, "carpet_north", [1, 0], 1),
                (1, 0, "carpet_east", [5, 1], 1),
                (0, 1, carpets[0], [-1, 5], 0),
                (-1, 0, carpets[1], [-1, -1], 0),
            ] {
                if grid.get(x + dx, y + dy) == CORRIDOR || rooms.get(x + dx, y + dy) & OPEN != 0 {
                    self.put(name, p.offset(0, up, 0), by, Turn::NONE);
                }
            }
        }
    }

    fn rooms(&mut self, house: &House, floor: usize) {
        let (grid, rooms) = (if floor == 2 { &house.attic } else { &house.base }, &house.rooms[floor]);
        let [wall, gate] =
            if floor == 0 { ["indoors_wall_1", "indoors_door_1"] } else { ["indoors_wall_2", "indoors_door_2"] };
        for (x, y) in cells() {
            let stairwell = floor == 2 && grid.get(x, y) == START;
            if grid.get(x, y) != ROOM && !stairwell {
                continue;
            }
            let room = rooms.get(x, y);
            let number = room & NUMBER;
            let stairwell = stairwell && room & OPEN != 0;
            let leads = |face: &usize| {
                let (x, y) = ahead(x, y, *face, 1);
                grid.get(x, y) == CORRIDOR
            };
            let ways: Vec<usize> =
                if room & ENTRANCE != 0 { HORIZONTAL.into_iter().filter(leads).collect() } else { Vec::new() };
            // A room without a door is secret.
            let door =
                if ways.is_empty() { (room & ORIGIN != 0).then_some(UP) } else { Some(*self.random.pick(&ways)) };
            let p = shifted(self.field(x, y, STOREYS[floor]), self.turn, -1, 0);
            let parted = |x: i32, y: i32| grid.is_house(x, y) && !house.is_room(floor, x, y, number);
            for (needed, face, by, turn) in [
                (parted(x - 1, y), WEST, [0, 0], Turn::NONE),
                (leads(&EAST) && !stairwell, EAST, [8, 0], Turn::NONE),
                (parted(x, y + 1), SOUTH, [7, 7], Turn::RIGHT),
                (leads(&NORTH) && !stairwell, NORTH, [7, -1], Turn::RIGHT),
            ] {
                if needed {
                    self.put(if door == Some(face) { gate } else { wall }, p, by, turn);
                }
            }
            match (room & KIND, door) {
                (SINGLE, door) => self.single(p, floor, door.unwrap_or(DOWN)),
                (DOUBLE, Some(door)) => {
                    if let Some(partner) = house.partner(floor, x, y, number) {
                        self.double(p, floor, door, partner, room & STAIRS != 0);
                    }
                }
                (QUAD, Some(UP)) => self.put("2x2_s1", p, [1, 0], Turn::NONE),
                (QUAD, Some(door)) => {
                    let side = clockwise(door);
                    let (nx, ny) = ahead(x, y, side, 1);
                    let side = if house.is_room(floor, nx, ny, number) { side } else { opposite(side) };
                    self.quad(p, floor, door, side);
                }
                _ => {}
            }
        }
    }

    fn single(&mut self, p: BlockPos, floor: usize, door: usize) {
        let mut name = self.numbered(if floor == 0 { "1x1_a" } else { "1x1_b" }, 5);
        let (by, turn) = match door {
            EAST => ([1, 0], Turn::NONE),
            NORTH => ([1, 6], Turn::LEFT),
            WEST => ([7, 6], Turn::HALF),
            SOUTH => ([7, 0], Turn::RIGHT),
            _ => {
                name = self.numbered("1x1_as", 4);
                ([1, 0], Turn::NONE)
            }
        };
        self.put(&name, p, by, turn);
    }

    fn double(&mut self, p: BlockPos, floor: usize, door: usize, partner: usize, stairs: bool) {
        const NONE: Turn = Turn::NONE;
        const RIGHT: Turn = Turn::RIGHT;
        const HALF: Turn = Turn::HALF;
        const LEFT: Turn = Turn::LEFT;
        let (by, turn, flip) = match (door, partner) {
            (EAST, SOUTH) => ([1, 0], NONE, Flip::None),
            (EAST, NORTH) => ([1, 6], NONE, Flip::Sides),
            (WEST, NORTH) => ([7, 6], HALF, Flip::None),
            (WEST, SOUTH) => ([7, 0], NONE, Flip::Front),
            (SOUTH, EAST) => ([1, 0], RIGHT, Flip::Sides),
            (SOUTH, WEST) => ([7, 0], RIGHT, Flip::None),
            (NORTH, WEST) => ([7, 6], RIGHT, Flip::Front),
            (NORTH, EAST) => ([1, 6], LEFT, Flip::None),
            (SOUTH, NORTH) => ([1, -8], NONE, Flip::None),
            (NORTH, SOUTH) => ([7, 14], HALF, Flip::None),
            (WEST, EAST) => ([15, 0], RIGHT, Flip::None),
            (EAST, WEST) => ([-7, 6], LEFT, Flip::None),
            (UP, EAST) => ([15, 0], RIGHT, Flip::None),
            (UP, SOUTH) => ([1, 0], NONE, Flip::None),
            _ => return,
        };
        let name = if door == UP {
            if floor == 0 { self.numbered("1x2_s", 2) } else { self.numbered("1x2_se", 1) }
        } else {
            match (floor, partner == opposite(door)) {
                (0, false) => self.numbered("1x2_a", 9),
                (0, true) => self.numbered("1x2_b", 5),
                (_, false) if stairs => "1x2_c_stairs".to_owned(),
                (_, true) if stairs => "1x2_d_stairs".to_owned(),
                (_, false) => self.numbered("1x2_c", 4),
                (_, true) => self.numbered("1x2_d", 5),
            }
        };
        self.add(&name, shifted(p, self.turn, by[0], by[1]), self.turn.then(turn), flip);
    }

    fn quad(&mut self, p: BlockPos, floor: usize, door: usize, side: usize) {
        let ([east, south], turn, flip) = match (door, side) {
            (EAST, SOUTH) => ([-7, 0], Turn::NONE, Flip::None),
            (EAST, _) => ([-7, 6], Turn::NONE, Flip::Sides),
            (NORTH, EAST) => ([1, 14], Turn::LEFT, Flip::None),
            (NORTH, _) => ([7, 14], Turn::LEFT, Flip::Sides),
            (SOUTH, WEST) => ([7, -8], Turn::RIGHT, Flip::None),
            (SOUTH, _) => ([1, -8], Turn::RIGHT, Flip::Sides),
            (_, NORTH) => ([15, 6], Turn::HALF, Flip::None),
            _ => ([15, 0], Turn::NONE, Flip::Front),
        };
        let name = if floor == 0 { self.numbered("2x2_a", 4) } else { self.numbered("2x2_b", 5) };
        self.add(&name, shifted(p, self.turn, east, south), self.turn.then(turn), flip);
    }

    fn numbered(&mut self, name: &str, count: i32) -> String {
        format!("{name}{}", self.random.below(count) + 1)
    }
}

/// Height of the three floors
const STOREYS: [i32; 3] = [0, 8, 19];

struct MansionPart {
    model: Arc<Model>,
    rules: Arc<Processor>,
    chest: u16,
    p: BlockPos,
    pose: Pose,
}

impl Part for MansionPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let settings =
            Settings { pose: self.pose, processors: vec![&*self.rules], guests: false, ..Settings::default() };
        cast(works, random, &self.model, self.p, settings, |works, random, name, p| {
            if let Some(side) = name.strip_prefix("Chest") {
                let region = &mut *works.region;
                if region.tables.is(region.get(p), self.chest) {
                    return;
                }
                let face = FACES.iter().position(|face| face.eq_ignore_ascii_case(side)).unwrap_or(NORTH);
                let facing = FACES[self.pose.turn.face(face)];
                region.set(p, region.tables.data.with(self.chest, "facing", facing));
                region.furnish(p, sealed("chest", "chests/woodland_mansion", random.long()));
                return;
            }
            let (mob, count) = match name {
                "Mage" => ("evoker", 1),
                "Warrior" => ("vindicator", 1),
                "Group of Allays" => ("allay", Random::linear(position_seed(p.x, p.y, p.z)).between(1, 3)),
                _ => return,
            };
            for _ in 0..count {
                settle_in(works, mob, p);
            }
            works.region.set(p, works.region.tables.blocks.air);
        });
    }
}

/// Base that connects the house to the ground.
struct Footing {
    rooms: Vec<Bounds>,
    cobblestone: u16,
}

impl Part for Footing {
    fn place(&self, works: &mut Works<'_, '_>, _: &mut Random) {
        let (clip, whole) = (works.clip, works.bounds);
        let region = &mut *works.region;
        for (x, z) in (clip.min.x..=clip.max.x).flat_map(|x| (clip.min.z..=clip.max.z).map(move |z| (x, z))) {
            let floor = BlockPos::new(x, whole.min.y, z);
            if region.is_air(floor) || !self.rooms.iter().any(|room| room.contains(floor)) {
                continue;
            }
            let mut p = floor.step(DOWN);
            while p.y > MIN_Y && (region.is_air(p) || region.tables.is_liquid(region.get(p))) {
                region.set(p, self.cobblestone);
                p.y -= 1;
            }
        }
    }
}
