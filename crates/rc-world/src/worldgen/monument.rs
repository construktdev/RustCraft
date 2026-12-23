//! Ocean monuments: a shell of prismarine in whose grid randomly connected rooms are distributed.

use std::sync::Arc;

use rc_data::GameData;
use rc_protocol::BlockPos;
use serde_json::Value;

use super::SEA_LEVEL;
use super::biome_set;
use super::cells::Bounds;
use super::climate::BiomeSet;
use super::frame::{Drawing, Frame, facing_box};
use super::proto::RAW_FLOOR;
use super::random::Random;
use super::relic::{settle_in, state};
use super::shape::{ALL, DOWN, EAST, HORIZONTAL, NORTH, SOUTH, UP, WEST, opposite};
use super::structure::{Part, Piece, Plan, Site, Works};

type Result<T> = std::result::Result<T, String>;

const NAMES: [(&str, &str); 4] =
    [("g", "prismarine"), ("l", "prismarine_bricks"), ("d", "dark_prismarine"), ("lamp", "sea_lantern")];

/// Section of the shell that is only created if the chunk touches this area `[x0, z0, x1, z1]`
struct Section([i32; 4], Drawing);

struct Marble {
    data: &'static GameData,
    bricks: u16,
    sponge: u16,
    hull: Vec<Section>,
    skirt: Drawing,
    rooms: Rooms,
}

struct Rooms {
    entry: Drawing,
    core: Drawing,
    penthouse: Drawing,
    wings: [Drawing; 2],
    simple: [Drawing; 3],
    pillar: Drawing,
    top: Drawing,
    long: Drawing,
    broad: Drawing,
    broad_tall: Drawing,
    long_tall: Drawing,
    ring: Drawing,
}

pub struct Monument {
    marble: Arc<Marble>,
    /// Only such biomes may surround the monument.
    sea: BiomeSet,
}

impl Monument {
    pub fn new(data: &'static GameData) -> Result<Self> {
        let sea = biome_set(data, &Value::from("#minecraft:required_ocean_monument_surrounding"))?;
        Ok(Self { marble: Arc::new(Marble::new(data)?), sea })
    }
}

impl Plan for Monument {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        const RADIUS: i32 = 29;
        let center = site.corner(SEA_LEVEL).offset(9, 0, 9);
        if !self.sea.contains(site.biome(center)) || !site.suits_center(RAW_FLOOR) {
            return Vec::new();
        }
        let near = Bounds { min: center, max: center }.grown(RADIUS);
        if !site.world.biomes_within(&near, |biome| self.sea.contains(biome)) {
            return Vec::new();
        }
        let facing = *site.random.pick(&HORIZONTAL);
        let bounds = facing_box(site.corner(39).offset(-29, 0, -29), facing, [58, 23, 58]);
        let halls = Halls::design(&mut site.random, &bounds, facing);
        vec![Piece::new(bounds, MonumentPart { marble: self.marble.clone(), facing, halls })]
    }
}

// --- Distribution of the rooms

struct Hall {
    index: usize,
    links: [Option<usize>; 6],
    open: [bool; 6],
    claimed: bool,
    seen: i32,
}

struct Graph(Vec<Hall>);

/// Entrance, position in the grid: five rooms wide, five deep and three high
const ENTRY: usize = 2;
const ROOF: usize = 1003;
const WINGS: [usize; 2] = [1001, 1002];

const fn cell(x: i32, y: i32, z: i32) -> usize {
    (y * 25 + z * 5 + x) as usize
}

impl Graph {
    fn link(&mut self, from: usize, face: usize, to: usize) {
        self.0[from].links[face] = Some(to);
        self.0[to].links[opposite(face)] = Some(from);
    }

    fn at(&self, hall: usize, path: &[usize]) -> usize {
        path.iter().fold(hall, |hall, face| self.0[hall].links[*face].unwrap_or(hall))
    }

    fn claim(&mut self, hall: usize, paths: &[&[usize]]) {
        for path in paths {
            let hall = self.at(hall, path);
            self.0[hall].claimed = true;
        }
    }

    /// Does a path lead from here to the entrance?
    fn leads_out(&mut self, hall: usize, entry: usize, search: i32) -> bool {
        if hall == entry {
            return true;
        }
        self.0[hall].seen = search;
        for face in ALL {
            if let Some(next) = self.0[hall].links[face].filter(|_| self.0[hall].open[face])
                && self.0[next].seen != search
                && self.leads_out(next, entry, search)
            {
                return true;
            }
        }
        false
    }

    /// Is the neighbor openly connected and still free?
    fn is_free(&self, hall: usize, face: usize) -> bool {
        let Hall { links, open, .. } = &self.0[hall];
        open[face] && links[face].is_some_and(|next| !self.0[next].claimed)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Entry,
    Core,
    Broad,
    BroadTall,
    Long,
    LongTall,
    Tall,
    Simple(u8),
    Top,
    Wing(u8),
    Penthouse,
}

struct Chamber {
    style: Style,
    bounds: Bounds,
    hall: usize,
}

struct Halls {
    graph: Graph,
    chambers: Vec<Chamber>,
}

impl Halls {
    fn design(random: &mut Random, whole: &Bounds, facing: usize) -> Self {
        let mut graph = Graph(Vec::new());
        let mut slots = [None; 75];
        let ground = (0..2).flat_map(|y| (0..5).flat_map(move |x| (0..4).map(move |z| (x, y, z))));
        let attic = (1..4).flat_map(|x| (0..2).map(move |z| (x, 2, z)));
        for (x, y, z) in ground.chain(attic) {
            slots[cell(x, y, z)] = Some(0);
        }
        let add = |graph: &mut Graph, index: usize| {
            graph.0.push(Hall { index, links: [None; 6], open: [false; 6], claimed: false, seen: 0 });
            graph.0.len() - 1
        };
        for (index, slot) in slots.iter_mut().enumerate() {
            *slot = slot.map(|_| add(&mut graph, index));
        }
        let hall = |x: i32, y: i32, z: i32| {
            let inside = (0..5).contains(&x) && (0..3).contains(&y) && (0..5).contains(&z);
            slots.get(if inside { cell(x, y, z) } else { usize::MAX }).copied().flatten()
        };
        for x in 0..5 {
            for z in 0..5 {
                for y in 0..3 {
                    let Some(from) = hall(x, y, z) else { continue };
                    for face in ALL {
                        let near = BlockPos::new(x, y, z).step(face);
                        if let Some(to) = hall(near.x, near.y, near.z) {
                            // In the grid z counts towards the north.
                            graph.link(from, if near.z == z { face } else { opposite(face) }, to);
                        }
                    }
                }
            }
        }
        let entry = slots[ENTRY].unwrap_or(0);
        let roof = add(&mut graph, ROOF);
        let wings = WINGS.map(|index| add(&mut graph, index));
        for (from, face, to) in [((2, 2, 0), UP, roof), ((0, 1, 0), SOUTH, wings[0]), ((4, 1, 0), SOUTH, wings[1])] {
            graph.link(hall(from.0, from.1, from.2).unwrap_or(entry), face, to);
            graph.0[to].claimed = true;
        }
        let core = hall(random.below(4), 0, 2).unwrap_or(entry);
        graph.claim(
            core,
            &[&[], &[EAST], &[NORTH], &[EAST, NORTH], &[UP], &[EAST, UP], &[NORTH, UP], &[EAST, NORTH, UP]],
        );
        let mut order: Vec<usize> = slots.iter().copied().flatten().collect();
        for index in order.iter().copied().chain([roof]) {
            graph.0[index].open = graph.0[index].links.map(|link| link.is_some());
        }
        random.shuffle(&mut order);
        let mut search = 1;
        for &from in &order {
            let mut closed = 0;
            for _ in 0..5 {
                if closed >= 2 {
                    break;
                }
                let face = random.below(6) as usize;
                let Some(to) = graph.0[from].links[face].filter(|_| graph.0[from].open[face]) else { continue };
                graph.0[from].open[face] = false;
                graph.0[to].open[opposite(face)] = false;
                let mut reaches = |hall: usize| {
                    search += 1;
                    graph.leads_out(hall, entry, search - 1)
                };
                if reaches(from) && reaches(to) {
                    closed += 1;
                } else {
                    graph.0[from].open[face] = true;
                    graph.0[to].open[opposite(face)] = true;
                }
            }
        }

        let origin = Frame::spot(whole, facing, 9, 0, 22);
        let mut chambers = Vec::new();
        let mut put = |graph: &Graph, style: Style, hall: usize, [w, h, d]: [i32; 3]| {
            let index = graph.0[hall].index as i32;
            let (x, y, z) = (index % 5, index / 25, index / 5 % 5);
            let away = match facing {
                NORTH | WEST => 1 - (z + d) * 8,
                _ => z * 8,
            };
            let corner = if matches!(facing, NORTH | SOUTH) {
                origin.offset(x * 8, y * 4, away)
            } else {
                origin.offset(away, y * 4, x * 8)
            };
            let bounds = facing_box(corner, facing, [w * 8, h * 4, d * 8]);
            chambers.push(Chamber { style, bounds, hall });
        };
        graph.0[entry].claimed = true;
        put(&graph, Style::Entry, entry, [1, 1, 1]);
        put(&graph, Style::Core, core, [2, 2, 2]);
        for hall in order {
            if graph.0[hall].claimed {
                continue;
            }
            let free = |face: usize| graph.is_free(hall, face);
            let free_above = |face: usize| graph.is_free(graph.at(hall, &[face]), UP);
            let (style, size, paths): (Style, _, &[&[usize]]) = if free(EAST) && free(UP) && free_above(EAST) {
                (Style::BroadTall, [2, 2, 1], &[&[], &[EAST], &[UP], &[EAST, UP]])
            } else if free(NORTH) && free(UP) && free_above(NORTH) {
                (Style::LongTall, [1, 2, 2], &[&[], &[NORTH], &[UP], &[NORTH, UP]])
            } else if free(NORTH) {
                (Style::Long, [1, 1, 2], &[&[], &[NORTH]])
            } else if free(EAST) {
                (Style::Broad, [2, 1, 1], &[&[], &[EAST]])
            } else if free(UP) {
                (Style::Tall, [1, 2, 1], &[&[], &[UP]])
            } else if graph.0[hall].open[UP..].iter().all(|open| !open) {
                (Style::Top, [1, 1, 1], &[&[]])
            } else {
                (Style::Simple(random.below(3) as u8), [1, 1, 1], &[&[]])
            };
            graph.claim(hall, paths);
            put(&graph, style, hall, size);
        }
        let area = |from: [i32; 3], to: [i32; 3]| {
            let corners = [from, to].map(|[x, y, z]| Frame::spot(whole, facing, x, y, z));
            Bounds::around(corners).unwrap_or(*whole)
        };
        let first = (random.int() & 1) as u8;
        for (style, from, to) in [
            (Style::Wing(first), [1, 1, 1], [23, 8, 21]),
            (Style::Wing(1 - first), [34, 1, 1], [56, 8, 21]),
            (Style::Penthouse, [22, 13, 22], [35, 17, 35]),
        ] {
            chambers.push(Chamber { style, bounds: area(from, to), hall: roof });
        }
        Self { graph, chambers }
    }
}

// --- Appearance

struct MonumentPart {
    marble: Arc<Marble>,
    facing: usize,
    halls: Halls,
}

impl Part for MonumentPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let whole = works.bounds;
        let marble = &*self.marble;
        let mut frame = Frame::new(works, whole, Some(self.facing));
        frame.flood([0, 0, 0, 58, SEA_LEVEL.max(64) - whole.min.y, 58]);
        for Section([x0, z0, x1, z1], drawing) in &marble.hull {
            let corners = [(*x0, *z0), (*x1, *z1)].map(|(x, z)| frame.at(x, 0, z));
            let clip = frame.works.clip;
            if Bounds::around(corners).is_some_and(|b| b.at_height(clip.min.y).meets(&clip)) {
                frame.draw(drawing, random);
            }
        }
        for x in 0..7 {
            for z in 0..7 {
                // The entrance stays free, there are no pillars inside.
                if (z == 0 && x == 3) || (!matches!(x, 0 | 6) && !matches!(z, 0 | 6)) {
                    continue;
                }
                for (x, z) in (0..4).flat_map(|dx| (0..4).map(move |dz| (x * 9 + dx, z * 9 + dz))) {
                    frame.set(marble.bricks, x, 0, z);
                    frame.pillar_down(marble.bricks, x, -1, z);
                }
            }
        }
        frame.draw(&marble.skirt, random);
        for chamber in &self.halls.chambers {
            if chamber.bounds.meets(&works.clip) {
                works.bounds = chamber.bounds;
                self.furnish(works, random, chamber);
            }
        }
        works.bounds = whole;
    }
}

impl MonumentPart {
    fn furnish(&self, works: &mut Works<'_, '_>, random: &mut Random, chamber: &Chamber) {
        let (marble, graph) = (&*self.marble, &self.halls.graph);
        let rooms = &marble.rooms;
        let mut frame = Frame::new(works, chamber.bounds, Some(self.facing));
        let frame = &mut frame;
        let hall = chamber.hall;
        let is_open = |path: &[usize], face: usize| graph.0[graph.at(hall, path)].open[face];
        let has_roof = |path: &[usize]| graph.0[graph.at(hall, path)].links[UP].is_none();
        let raised = graph.0[hall].index / 25 > 0;
        let draw = |frame: &mut Frame<'_, '_, '_>, random: &mut Random, text: &str| {
            if let Ok(drawing) = Drawing::with_names(marble.data, &NAMES, text) {
                frame.draw(&drawing, random);
            }
        };
        let floor = |frame: &mut Frame<'_, '_, '_>, random: &mut Random, x: i32, z: i32, path: &[usize]| {
            if raised {
                let hole = is_open(path, DOWN);
                let drawing = Drawing::with_names(marble.data, &NAMES, if hole { FLOOR_WITH_HOLE } else { FLOOR });
                if let Ok(drawing) = drawing {
                    frame.draw_at(&drawing, [x, 0, z], random);
                }
            }
        };
        match chamber.style {
            Style::Entry => {
                frame.draw(&rooms.entry, random);
                for (face, area) in
                    [(NORTH, [3, 1, 7, 4, 2, 7]), (WEST, [0, 1, 3, 1, 2, 4]), (EAST, [6, 1, 3, 7, 2, 4])]
                {
                    if is_open(&[], face) {
                        frame.flood(area);
                    }
                }
            }
            Style::Core => frame.draw(&rooms.core, random),
            Style::Penthouse => {
                frame.draw(&rooms.penthouse, random);
                self.elder(frame, 6, 1, 6);
            }
            Style::Wing(design) => {
                frame.draw(&rooms.wings[usize::from(design)], random);
                let (y, z) = if design == 0 { (2, 16) } else { (5, 13) };
                self.elder(frame, 11, y, z);
            }
            Style::Broad => {
                floor(frame, random, 8, 0, &[EAST]);
                floor(frame, random, 0, 0, &[]);
                for (path, text) in [(&[][..], "^1 4 1 7 4 6 g"), (&[EAST], "^8 4 1 14 4 6 g")] {
                    if has_roof(path) {
                        draw(frame, random, text);
                    }
                }
                frame.draw(&rooms.broad, random);
                self.gates(frame, EAST, hall, 0);
            }
            Style::BroadTall => {
                floor(frame, random, 8, 0, &[EAST]);
                floor(frame, random, 0, 0, &[]);
                for (path, text) in [(&[UP][..], "^1 8 1 7 8 6 g"), (&[EAST, UP], "^8 8 1 14 8 6 g")] {
                    if has_roof(path) {
                        draw(frame, random, text);
                    }
                }
                frame.draw(&rooms.broad_tall, random);
                self.gates(frame, EAST, hall, 0);
                self.gates(frame, EAST, graph.at(hall, &[UP]), 4);
            }
            Style::Long => {
                floor(frame, random, 0, 8, &[NORTH]);
                floor(frame, random, 0, 0, &[]);
                for (path, text) in [(&[][..], "^1 4 1 6 4 7 g"), (&[NORTH], "^1 4 8 6 4 14 g")] {
                    if has_roof(path) {
                        draw(frame, random, text);
                    }
                }
                frame.draw(&rooms.long, random);
                self.gates(frame, NORTH, hall, 0);
            }
            Style::LongTall => {
                floor(frame, random, 0, 8, &[NORTH]);
                floor(frame, random, 0, 0, &[]);
                for (path, text) in [(&[UP][..], "^1 8 1 6 8 7 g"), (&[NORTH, UP], "^1 8 8 6 8 14 g")] {
                    if has_roof(path) {
                        draw(frame, random, text);
                    }
                }
                frame.draw(&rooms.long_tall, random);
                self.gates(frame, NORTH, hall, 0);
                for (path, face, [x0, y0, z0, x1, y1, z1]) in LONG_GATES {
                    if !is_open(if path { &[UP, NORTH] } else { &[UP] }, face) {
                        continue;
                    }
                    frame.flood([x0, y0 + 4, z0, x1, y1 + 4, z1]);
                    // A walkway runs below the side doors on the upper floor.
                    let (near, far) = (z0 - 1, z0 + 2);
                    let (inner, outer) = match face {
                        EAST => (5, 6),
                        WEST => (2, 1),
                        _ => continue,
                    };
                    frame.fill([inner.min(outer), 4, near, inner.max(outer), 4, far], marble.bricks);
                    frame.fill([outer, 1, near, outer, 3, near], marble.bricks);
                    frame.fill([outer, 1, far, outer, 3, far], marble.bricks);
                }
            }
            Style::Tall => {
                floor(frame, random, 0, 0, &[]);
                if has_roof(&[UP]) {
                    draw(frame, random, "^1 8 1 6 8 6 g");
                }
                frame.draw(&rooms.ring, random);
                for (path, y) in [(&[][..], 1), (&[UP], 5)] {
                    for (face, at, along_x) in [(SOUTH, 0, true), (NORTH, 7, true), (WEST, 0, false), (EAST, 7, false)]
                    {
                        let wall = |from: i32, y0: i32, to: i32, y1: i32| {
                            if along_x { [from, y0, at, to, y1, at] } else { [at, y0, from, at, y1, to] }
                        };
                        if is_open(path, face) {
                            frame.fill(wall(2, y, 2, y + 2), marble.bricks);
                            frame.fill(wall(5, y, 5, y + 2), marble.bricks);
                            frame.fill(wall(3, y + 2, 4, y + 2), marble.bricks);
                        } else {
                            frame.fill(wall(0, y, 7, y + 2), marble.bricks);
                            let stone = marble.data.parse_state("prismarine").unwrap_or(marble.bricks);
                            frame.fill(wall(0, y + 1, 7, y + 1), stone);
                        }
                    }
                }
            }
            Style::Top => {
                floor(frame, random, 0, 0, &[]);
                if has_roof(&[]) {
                    draw(frame, random, "^1 4 1 6 4 6 g");
                }
                for (x, z) in (1..=6).flat_map(|x| (1..=6).map(move |z| (x, z))) {
                    if random.below(3) != 0 {
                        let y = if random.below(4) == 0 { 2 } else { 3 };
                        frame.fill([x, y, z, x, 3, z], marble.sponge);
                    }
                }
                frame.draw(&rooms.top, random);
                if is_open(&[], SOUTH) {
                    frame.flood([3, 1, 0, 4, 2, 0]);
                }
            }
            Style::Simple(design) => {
                floor(frame, random, 0, 0, &[]);
                if has_roof(&[]) {
                    draw(frame, random, "^1 4 1 6 4 6 g");
                }
                let openings = graph.0[hall].open.iter().filter(|open| **open).count();
                let pillar = design != 0 && random.coin() && !is_open(&[], DOWN) && !is_open(&[], UP) && openings > 1;
                frame.draw(&rooms.simple[usize::from(design)], random);
                for (i, face) in [SOUTH, NORTH, WEST, EAST].into_iter().enumerate() {
                    let open = is_open(&[], face);
                    let text = match design {
                        0 if open => ARCHES[i],
                        0 => NICHES[i],
                        1 if !open => WALLS[i],
                        2 if open => GATES[i],
                        _ => continue,
                    };
                    draw(frame, random, text);
                }
                if pillar {
                    frame.draw(&rooms.pillar, random);
                }
            }
        }
    }

    /// Opens the doors of a double room.
    fn gates(&self, frame: &mut Frame<'_, '_, '_>, across: usize, hall: usize, up: i32) {
        let graph = &self.halls.graph;
        let gates = if across == EAST { &BROAD_GATES } else { &LONG_GATES };
        for (far, face, [x0, y0, z0, x1, y1, z1]) in gates {
            let hall = if *far { graph.at(hall, &[across]) } else { hall };
            if graph.0[hall].open[*face] {
                frame.flood([*x0, y0 + up, *z0, *x1, y1 + up, *z1]);
            }
        }
    }

    fn elder(&self, frame: &mut Frame<'_, '_, '_>, x: i32, y: i32, z: i32) {
        let p = frame.at(x, y, z);
        if frame.inside(p) {
            settle_in(frame.works, "elder_guardian", p);
        }
    }
}

/// Door of a double room: does it belong to the rear half, on which side and where?
type Gate = (bool, usize, [i32; 6]);

const BROAD_GATES: [Gate; 6] = [
    (false, SOUTH, [3, 1, 0, 4, 2, 0]),
    (false, NORTH, [3, 1, 7, 4, 2, 7]),
    (false, WEST, [0, 1, 3, 0, 2, 4]),
    (true, SOUTH, [11, 1, 0, 12, 2, 0]),
    (true, NORTH, [11, 1, 7, 12, 2, 7]),
    (true, EAST, [15, 1, 3, 15, 2, 4]),
];
const LONG_GATES: [Gate; 6] = [
    (false, SOUTH, [3, 1, 0, 4, 2, 0]),
    (false, EAST, [7, 1, 3, 7, 2, 4]),
    (false, WEST, [0, 1, 3, 0, 2, 4]),
    (true, NORTH, [3, 1, 15, 4, 2, 15]),
    (true, WEST, [0, 1, 11, 0, 2, 12]),
    (true, EAST, [7, 1, 11, 7, 2, 12]),
];

const FLOOR: &str = "0 0 0 7 0 7 g";
const FLOOR_WITH_HOLE: &str = "
    0 0 0 2 0 7 g; 5 0 0 7 0 7 g; 3 0 0 4 0 2 g; 3 0 5 4 0 7 g
    3 0 2 4 0 2 l; 3 0 5 4 0 5 l; 2 0 3 2 0 4 l; 5 0 3 5 0 4 l";
/// Sides of a corner room with and without a door: south, north, west and east
const ARCHES: [&str; 4] = ["3 3 0 4 3 0 l", "3 3 7 4 3 7 l", "0 3 3 0 3 4 l", "7 3 3 7 3 4 l"];
const NICHES: [&str; 4] = [
    "3 3 0 4 3 1 l; 3 2 0 4 2 0 g; 3 1 0 4 1 1 l",
    "3 3 6 4 3 7 l; 3 2 7 4 2 7 g; 3 1 6 4 1 7 l",
    "0 3 3 1 3 4 l; 0 2 3 0 2 4 g; 0 1 3 1 1 4 l",
    "6 3 3 7 3 4 l; 7 2 3 7 2 4 g; 6 1 3 7 1 4 l",
];
const WALLS: [&str; 4] = [
    "1 3 0 6 3 0 l; 1 2 0 6 2 0 g; 1 1 0 6 1 0 l",
    "1 3 7 6 3 7 l; 1 2 7 6 2 7 g; 1 1 7 6 1 7 l",
    "0 3 1 0 3 6 l; 0 2 1 0 2 6 g; 0 1 1 0 1 6 l",
    "7 3 1 7 3 6 l; 7 2 1 7 2 6 g; 7 1 1 7 1 6 l",
];
const GATES: [&str; 4] = ["3 1 0 4 2 0 =", "3 1 7 4 2 7 =", "0 1 3 0 2 4 =", "7 1 3 7 2 4 ="];

const ENTRY_ROOM: &str = "
    0 3 0 2 3 7 l; 5 3 0 7 3 7 l; 0 2 0 1 2 7 l; 6 2 0 7 2 7 l; 0 1 0 0 1 7 l; 7 1 0 7 1 7 l
    0 1 7 7 3 7 l; 1 1 0 2 3 0 l; 5 1 0 6 3 0 l";
const CORE_ROOM: &str = "
    6 3 6 9 6 9 d; 7 4 7 8 5 8 gold_block
    6 3 6 lamp; 6 3 9 lamp; 9 3 6 lamp; 9 3 9 lamp; 6 6 6 lamp; 6 6 9 lamp; 9 6 6 lamp; 9 6 9 lamp
    5 1 6 5 2 6 l; 5 1 9 5 2 9 l; 10 1 6 10 2 6 l; 10 1 9 10 2 9 l
    6 1 5 6 2 5 l; 9 1 5 9 2 5 l; 6 1 10 6 2 10 l; 9 1 10 9 2 10 l
    5 2 5 5 6 5 l; 5 2 10 5 6 10 l; 10 2 5 10 6 5 l; 10 2 10 10 6 10 l
    5 7 1 5 7 6 l; 10 7 1 10 7 6 l; 5 7 9 5 7 14 l; 10 7 9 10 7 14 l
    1 7 5 6 7 5 l; 1 7 10 6 7 10 l; 9 7 5 14 7 5 l; 9 7 10 14 7 10 l
    2 1 2 2 1 3 l; 3 1 2 l; 13 1 2 13 1 3 l; 12 1 2 l; 2 1 12 2 1 13 l; 3 1 13 l; 13 1 12 13 1 13 l; 12 1 13 l";
const BROAD_ROOM: &str = "
    0 3 0 0 3 7 l; 15 3 0 15 3 7 l; 1 3 0 15 3 0 l; 1 3 7 14 3 7 l
    0 2 0 0 2 7 g; 15 2 0 15 2 7 g; 1 2 0 15 2 0 g; 1 2 7 14 2 7 g
    0 1 0 0 1 7 l; 15 1 0 15 1 7 l; 1 1 0 15 1 0 l; 1 1 7 14 1 7 l
    5 1 0 10 1 4 l; 6 2 0 9 2 3 g; 5 3 0 10 3 4 l; 6 2 3 lamp; 9 2 3 lamp";
const BROAD_TALL_ROOM: &str = "
    2 1 3 2 7 4 l; 3 1 2 4 7 2 l; 3 1 5 4 7 5 l; 13 1 3 13 7 4 l; 11 1 2 12 7 2 l; 11 1 5 12 7 5 l
    5 1 3 5 3 4 l; 10 1 3 10 3 4 l; 5 7 2 10 7 5 l
    5 5 2 5 7 2 l; 10 5 2 10 7 2 l; 5 5 5 5 7 5 l; 10 5 5 10 7 5 l
    6 6 2 l; 9 6 2 l; 6 6 5 l; 9 6 5 l; 5 4 3 6 4 4 l; 9 4 3 10 4 4 l
    5 4 2 lamp; 5 4 5 lamp; 10 4 2 lamp; 10 4 5 lamp";
const LONG_ROOM: &str = "
    0 3 0 0 3 15 l; 7 3 0 7 3 15 l; 1 3 0 7 3 0 l; 1 3 15 6 3 15 l
    0 2 0 0 2 15 g; 7 2 0 7 2 15 g; 1 2 0 7 2 0 g; 1 2 15 6 2 15 g
    0 1 0 0 1 15 l; 7 1 0 7 1 15 l; 1 1 0 7 1 0 l; 1 1 15 6 1 15 l
    1 1 1 1 1 2 l; 6 1 1 6 1 2 l; 1 3 1 1 3 2 l; 6 3 1 6 3 2 l
    1 1 13 1 1 14 l; 6 1 13 6 1 14 l; 1 3 13 1 3 14 l; 6 3 13 6 3 14 l
    2 1 6 2 3 6 l; 5 1 6 5 3 6 l; 2 1 9 2 3 9 l; 5 1 9 5 3 9 l
    3 2 6 4 2 6 l; 3 2 9 4 2 9 l; 2 2 7 2 2 8 l; 5 2 7 5 2 8 l
    2 2 5 lamp; 5 2 5 lamp; 2 2 10 lamp; 5 2 10 lamp; 2 3 5 l; 5 3 5 l; 2 3 10 l; 5 3 10 l";
const RING: &str = "
    0 4 0 0 4 7 l; 7 4 0 7 4 7 l; 1 4 0 6 4 0 l; 1 4 7 6 4 7 l
    2 4 1 2 4 2 l; 1 4 2 l; 5 4 1 5 4 2 l; 6 4 2 l; 2 4 5 2 4 6 l; 1 4 5 l; 5 4 5 5 4 6 l; 6 4 5 l";
const CORNERS: &str = "
    0 1 0 2 1 2 l; 0 3 0 2 3 2 l; 0 2 0 0 2 2 g; 1 2 0 2 2 0 g; 1 2 1 lamp
    5 1 0 7 1 2 l; 5 3 0 7 3 2 l; 7 2 0 7 2 2 g; 5 2 0 6 2 0 g; 6 2 1 lamp
    0 1 5 2 1 7 l; 0 3 5 2 3 7 l; 0 2 5 0 2 7 g; 1 2 7 2 2 7 g; 1 2 6 lamp
    5 1 5 7 1 7 l; 5 3 5 7 3 7 l; 7 2 5 7 2 7 g; 5 2 7 6 2 7 g; 6 2 6 lamp";
const COLUMNS: &str = "
    2 1 2 2 3 2 l; 2 1 5 2 3 5 l; 5 1 5 5 3 5 l; 5 1 2 5 3 2 l; 2 2 2 lamp; 2 2 5 lamp; 5 2 5 lamp; 5 2 2 lamp
    0 1 0 1 3 0 l; 0 1 1 0 3 1 l; 0 1 7 1 3 7 l; 0 1 6 0 3 6 l
    6 1 7 7 3 7 l; 7 1 6 7 3 6 l; 6 1 0 7 3 0 l; 7 1 1 7 3 1 l
    1 2 0 g; 0 2 1 g; 1 2 7 g; 0 2 6 g; 6 2 7 g; 7 2 6 g; 6 2 0 g; 7 2 1 g";
const BANDS: &str = "
    0 1 0 0 1 7 l; 7 1 0 7 1 7 l; 1 1 0 6 1 0 l; 1 1 7 6 1 7 l
    0 2 0 0 2 7 d; 7 2 0 7 2 7 d; 1 2 0 6 2 0 d; 1 2 7 6 2 7 d
    0 3 0 0 3 7 l; 7 3 0 7 3 7 l; 1 3 0 6 3 0 l; 1 3 7 6 3 7 l
    0 1 3 0 2 4 d; 7 1 3 7 2 4 d; 3 1 0 4 2 0 d; 3 1 7 4 2 7 d";
const PENTHOUSE: &str = "
    2 -1 2 11 -1 11 l; 0 -1 0 1 -1 11 g; 12 -1 0 13 -1 11 g; 2 -1 0 11 -1 1 g; 2 -1 12 11 -1 13 g
    0 0 0 0 0 13 l; 13 0 0 13 0 13 l; 1 0 0 12 0 0 l; 1 0 13 12 0 13 l
    0 0 2 lamp; 13 0 2 lamp; 2 0 0 lamp; 0 0 5 lamp; 13 0 5 lamp; 5 0 0 lamp
    0 0 8 lamp; 13 0 8 lamp; 8 0 0 lamp; 0 0 11 lamp; 13 0 11 lamp; 11 0 0 lamp
    2 0 3 4 0 9 l; 9 0 3 11 0 9 l; 4 0 9 9 0 11 l; 5 0 8 l; 8 0 8 l; 10 0 10 l; 3 0 10 l
    3 0 3 3 0 7 d; 10 0 3 10 0 7 d; 6 0 10 7 0 10 d
    3 0 2 3 2 2 l; 3 0 5 3 2 5 l; 3 0 8 3 2 8 l; 10 0 2 10 2 2 l; 10 0 5 10 2 5 l; 10 0 8 10 2 8 l
    5 0 10 5 2 10 l; 8 0 10 8 2 10 l; 6 -1 7 7 -1 8 d; 6 -1 3 7 -1 4 =";
const FIRST_WING: &str = "
    10 3 20 12 3 20 l; 9 2 19 13 2 20 l; 8 1 18 14 1 20 l; 7 0 17 15 0 20 l
    7 0 6 15 0 16 l; 6 0 6 6 3 20 l; 16 0 6 16 3 20 l; 7 1 7 7 1 20 l; 15 1 7 15 1 20 l
    7 1 6 9 3 6 l; 13 1 6 15 3 6 l; 8 1 7 9 1 7 l; 13 1 7 14 1 7 l; 9 0 5 13 0 5 l
    10 0 7 12 0 7 d; 8 0 10 8 0 12 d; 14 0 10 14 0 12 d
    6 3 18 lamp; 16 3 18 lamp; 6 3 15 lamp; 16 3 15 lamp; 6 3 12 lamp; 16 3 12 lamp; 6 3 9 lamp; 16 3 9 lamp
    10 0 10 lamp; 12 0 10 lamp; 10 0 12 lamp; 12 0 12 lamp; 8 3 6 lamp; 14 3 6 lamp
    4 2 4 l; 4 1 4 lamp; 4 0 4 l; 18 2 4 l; 18 1 4 lamp; 18 0 4 l
    4 2 18 l; 4 1 18 lamp; 4 0 18 l; 18 2 18 l; 18 1 18 lamp; 18 0 18 l
    9 7 20 l; 13 7 20 l; 6 0 21 7 4 21 l; 15 0 21 16 4 21 l";
const SECOND_WING: &str = "
    9 3 18 13 3 20 l; 9 0 18 9 2 18 l; 13 0 18 13 2 18 l
    9 6 20 l; 9 5 20 lamp; 9 4 20 l; 13 6 20 l; 13 5 20 lamp; 13 4 20 l; 7 3 7 15 3 14 l
    10 0 10 10 6 10 l; 10 0 12 10 6 12 l; 10 0 10 lamp; 10 0 12 lamp; 10 4 10 lamp; 10 4 12 lamp
    12 0 10 12 6 10 l; 12 0 12 12 6 12 l; 12 0 10 lamp; 12 0 12 lamp; 12 4 10 lamp; 12 4 12 lamp
    8 0 7 8 2 7 l; 8 0 14 8 2 14 l; 14 0 7 14 2 7 l; 14 0 14 14 2 14 l
    8 3 8 8 3 13 d; 14 3 8 14 3 13 d";

const GATEWAY: &str = "
    15 0 21 42 0 21 g; 26 1 21 31 3 21 =; 21 12 21 36 12 21 g; 17 11 21 40 11 21 g; 16 10 21 41 10 21 g
    15 7 21 42 9 21 g; 16 6 21 41 6 21 g; 17 5 21 40 5 21 g; 21 4 21 36 4 21 g; 22 3 21 26 3 21 g
    31 3 21 35 3 21 g; 23 2 21 25 2 21 g; 32 2 21 34 2 21 g; 28 4 20 29 4 21 l
    27 3 21 l; 30 3 21 l; 26 2 21 l; 31 2 21 l; 25 1 21 l; 32 1 21 l
    28 6 21 d; 29 6 21 d; 27 7 21 d; 30 7 21 d; 26 8 21 d; 31 8 21 d; 25 9 21 d; 32 9 21 d
    24 10 21 d; 33 10 21 d; 23 11 21 d; 34 11 21 d; 22 12 21 d; 35 12 21 d
    28 9 21 d; 29 9 21 d; 27 10 21 d; 30 10 21 d; 26 11 21 d; 31 11 21 d; 25 12 21 d; 32 12 21 d
    28 12 21 d; 29 12 21 d
    22 8 21 d; 22 9 21 d; 35 8 21 d; 35 9 21 d; 20 8 21 d; 20 9 21 d; 37 8 21 d; 37 9 21 d
    18 8 21 d; 18 9 21 d; 39 8 21 d; 39 9 21 d
    15 13 21 42 15 21 =; 15 1 21 15 6 21 =; 16 1 21 16 5 21 =; 17 1 21 20 4 21 =; 21 1 21 21 3 21 =
    22 1 21 22 2 21 =; 23 1 21 24 1 21 =; 42 1 21 42 6 21 =; 41 1 21 41 5 21 =; 37 1 21 40 4 21 =
    36 1 21 36 3 21 =; 33 1 21 34 1 21 =; 35 1 21 35 2 21 =";
const CROWN: &str = "
    25 16 25 32 16 32 g; 25 17 25 25 19 25 l; 32 17 25 32 19 25 l; 25 17 32 25 19 32 l; 32 17 32 32 19 32 l
    26 20 26 l; 27 21 27 l; 27 20 27 lamp; 26 20 31 l; 27 21 30 l; 27 20 30 lamp
    31 20 31 l; 30 21 30 l; 30 20 30 lamp; 31 20 26 l; 30 21 27 l; 30 20 27 lamp
    28 21 27 29 21 27 g; 27 21 28 27 21 29 g; 28 21 30 29 21 30 g; 30 21 28 30 21 29 g";

/// Text of a drawing that is put together step by step.
#[derive(Default)]
struct Sketch(String);

impl Sketch {
    fn put(&mut self, area: [i32; 6], block: &str) {
        for n in area {
            self.0 += &format!("{n} ");
        }
        self.0 += block;
        self.0.push('\n');
    }

    fn dot(&mut self, x: i32, y: i32, z: i32, block: &str) {
        self.put([x, y, z, x, y, z], block);
    }

    fn add(&mut self, text: &str) {
        self.0 += text;
        self.0.push('\n');
    }
}

fn wing(mirrored: bool, x: i32) -> String {
    let mut s = Sketch::default();
    s.put([x, 0, 0, x + 24, 0, 20], "g");
    s.put([x, 1, 0, x + 24, 10, 20], "=");
    for i in 0..4 {
        s.put([x + i, i + 1, i, x + i, i + 1, 20], "l");
        s.put([x + i + 7, i + 5, i + 7, x + i + 7, i + 5, 20], "l");
        s.put([x + 17 - i, i + 5, i + 7, x + 17 - i, i + 5, 20], "l");
        s.put([x + 24 - i, i + 1, i, x + 24 - i, i + 1, 20], "l");
        s.put([x + i + 1, i + 1, i, x + 23 - i, i + 1, i], "l");
        s.put([x + i + 8, i + 5, i + 7, x + 16 - i, i + 5, i + 7], "l");
    }
    s.put([x + 4, 4, 4, x + 6, 4, 20], "g");
    s.put([x + 7, 4, 4, x + 17, 4, 6], "g");
    s.put([x + 18, 4, 4, x + 20, 4, 20], "g");
    s.put([x + 11, 8, 11, x + 13, 8, 20], "g");
    for z in [12, 15, 18] {
        s.dot(x + 12, 9, z, "l");
    }
    let (left, right) = if mirrored { (x + 19, x + 5) } else { (x + 5, x + 19) };
    for z in [20, 17, 14, 11, 8, 5] {
        s.dot(left, 5, z, "l");
    }
    for z in [19, 16, 13, 10, 7] {
        s.dot(right, 5, z, "l");
    }
    for i in 0..4 {
        s.dot(if mirrored { x + 7 + i * 3 } else { x + 17 - i * 3 }, 5, 5, "l");
    }
    s.dot(right, 5, 5, "l");
    s.put([x + 11, 1, 12, x + 13, 7, 12], "g");
    s.put([x + 12, 1, 11, x + 12, 7, 13], "g");
    s.0
}

fn arches() -> String {
    let mut s = Sketch::default();
    s.put([25, 0, 0, 32, 8, 20], "=");
    for z in [5, 9, 13, 17] {
        for (post, rail, [low, high, lamp]) in [(24, [22, 23], [25, 26, 26]), (33, [34, 35], [32, 31, 31])] {
            s.put([post, 2, z, post, 4, z], "l");
            s.put([rail[0], 4, z, rail[1], 4, z], "l");
            s.dot(low, 5, z, "l");
            s.dot(high, 6, z, "l");
            s.dot(lamp, 5, z, "lamp");
        }
        s.put([27, 6, z, 30, 6, z], "g");
    }
    s.0
}

fn roof() -> String {
    let mut s = Sketch::default();
    s.add("21 0 22 36 0 36 g; 21 1 22 36 23 36 =");
    for i in 0..4 {
        s.put([21 + i, 13 + i, 21 + i, 36 - i, 13 + i, 21 + i], "l");
        s.put([21 + i, 13 + i, 36 - i, 36 - i, 13 + i, 36 - i], "l");
        s.put([21 + i, 13 + i, 22 + i, 21 + i, 13 + i, 35 - i], "l");
        s.put([36 - i, 13 + i, 22 + i, 36 - i, 13 + i, 35 - i], "l");
    }
    s.add(CROWN);
    s.0
}

/// Walls in three levels, per level left, right and rear
fn walls() -> [([i32; 4], String); 9] {
    let steps = |s: &mut Sketch, x: i32, out: i32, y: i32, end: i32, taper: i32| {
        for i in 0..4 {
            let x = x + i * out;
            s.put([x, i + y, 21, x, i + y, end - i * taper], "l");
        }
    };
    let mut all: [Sketch; 9] = Default::default();
    let [low_left, low_right, low_back, mid_left, mid_right, mid_back, top_left, top_right, top_back] = &mut all;

    low_left.add("0 0 21 6 0 57 g; 0 1 21 6 7 57 =; 4 4 21 6 4 53 g");
    steps(low_left, 0, 1, 1, 57, 1);
    for z in (23..53).step_by(3).chain([52]) {
        low_left.dot(5, 5, z, "l");
    }
    steps(low_left, 0, 1, 1, 57, 1);
    low_left.add("4 1 52 6 3 52 g; 5 1 51 5 3 53 g");
    low_right.add("51 0 21 57 0 57 g; 51 1 21 57 7 57 =; 51 4 21 53 4 53 g");
    steps(low_right, 57, -1, 1, 57, 1);
    for z in (23..53).step_by(3).chain([52]) {
        low_right.dot(52, 5, z, "l");
    }
    low_right.add("51 1 52 53 3 52 g; 52 1 51 52 3 53 g");
    low_back.add("7 0 51 50 0 57 g; 7 1 51 50 10 57 =");
    for i in 0..4 {
        low_back.put([i + 1, i + 1, 57 - i, 56 - i, i + 1, 57 - i], "l");
    }

    mid_left.add("7 0 21 13 0 50 g; 7 1 21 13 10 50 =; 11 8 21 13 8 53 g");
    steps(mid_left, 7, 1, 5, 54, 0);
    mid_right.add("44 0 21 50 0 50 g; 44 1 21 50 10 50 =; 44 8 21 46 8 53 g");
    steps(mid_right, 50, -1, 5, 54, 0);
    for z in (21..=45).step_by(3) {
        mid_left.dot(12, 9, z, "l");
        mid_right.dot(45, 9, z, "l");
    }
    mid_back.add("14 0 44 43 0 50 g; 14 1 44 43 10 50 =");
    for x in (12..=45).step_by(3) {
        mid_back.dot(x, 9, 45, "l");
        mid_back.dot(x, 9, 52, "l");
        if matches!(x, 12 | 18 | 24 | 33 | 39 | 45) {
            for (y, z) in
                [(9, 47), (9, 50), (10, 45), (10, 46), (10, 51), (10, 52), (11, 47), (11, 50), (12, 48), (12, 49)]
            {
                mid_back.dot(x, y, z, "l");
            }
        }
    }
    for i in 0..3 {
        mid_back.put([8 + i, 5 + i, 54, 49 - i, 5 + i, 54], "g");
    }
    mid_back.add("11 8 54 46 8 54 l; 14 8 44 43 8 53 g");

    top_left.add("14 0 21 20 0 43 g; 14 1 22 20 14 43 =; 18 12 22 20 12 39 g; 18 12 21 20 12 21 l");
    steps(top_left, 14, 1, 9, 43, 1);
    top_right.add("37 0 21 43 0 43 g; 37 1 22 43 14 43 =; 37 12 22 39 12 39 g; 37 12 21 39 12 21 l");
    steps(top_right, 43, -1, 9, 43, 1);
    for z in (23..=39).step_by(3) {
        top_left.dot(19, 13, z, "l");
        top_right.dot(38, 13, z, "l");
    }
    top_back.add("21 0 37 36 0 43 g; 21 1 37 36 14 43 =; 21 12 37 36 12 39 g");
    for i in 0..4 {
        top_back.put([15 + i, i + 9, 43 - i, 42 - i, i + 9, 43 - i], "l");
    }
    for x in (21..=36).step_by(3) {
        top_back.dot(x, 13, 38, "l");
    }

    let areas = [
        [0, 21, 6, 58],
        [51, 21, 58, 58],
        [0, 51, 57, 57],
        [7, 21, 13, 50],
        [44, 21, 50, 54],
        [8, 44, 49, 54],
        [14, 21, 20, 43],
        [37, 21, 43, 43],
        [15, 37, 42, 43],
    ];
    let mut all = all.into_iter();
    areas.map(|area| (area, all.next().unwrap_or_default().0))
}

/// The water around the monument, wider towards the top.
fn skirt() -> String {
    let mut s = Sketch::default();
    for i in 0..5 {
        let y = i * 2;
        s.put([-1 - i, y, -1 - i, -1 - i, 23, 58 + i], "=");
        s.put([58 + i, y, -1 - i, 58 + i, 23, 58 + i], "=");
        s.put([-i, y, -1 - i, 57 + i, 23, -1 - i], "=");
        s.put([-i, y, 58 + i, 57 + i, 23, 58 + i], "=");
    }
    s.0
}

/// Walls of a double room across two floors, with two darker bands
fn tall_walls(x: i32, z: i32, long_x: i32) -> String {
    let mut s = Sketch::default();
    for y in 1..=7 {
        let block = if matches!(y, 2 | 6) { "g" } else { "l" };
        s.put([0, y, 0, 0, y, z], block);
        s.put([x, y, 0, x, y, z], block);
        s.put([1, y, 0, long_x, y, 0], block);
        s.put([1, y, z, x - 1, y, z], block);
    }
    s.0
}

fn core() -> String {
    let mut s = Sketch::default();
    s.add("^1 8 0 14 8 14 g");
    s.add("0 7 0 0 7 15 l; 15 7 0 15 7 15 l; 1 7 0 15 7 0 l; 1 7 15 14 7 15 l");
    for y in 1..=6 {
        let block = if matches!(y, 2 | 6) { "g" } else { "l" };
        for x in [0, 15] {
            for (from, to) in [(0, 1), (6, 9), (14, 15)] {
                s.put([x, y, from, x, y, to], block);
            }
        }
        for (from, to, z) in [(1, 1, 0), (6, 9, 0), (14, 14, 0), (1, 14, 15)] {
            s.put([from, y, z, to, y, z], block);
        }
    }
    s.add(CORE_ROOM);
    s.0
}

impl Marble {
    fn new(data: &'static GameData) -> Result<Self> {
        let draw = |text: &str| Drawing::with_names(data, &NAMES, text);
        let mut hull = vec![
            Section([0, 0, 23, 20], draw(&wing(false, 0))?),
            Section([33, 0, 56, 20], draw(&wing(true, 33))?),
            Section([22, 5, 35, 17], draw(&arches())?),
            Section([15, 20, 42, 21], draw(GATEWAY)?),
            Section([21, 21, 36, 36], draw(&roof())?),
        ];
        for (area, text) in walls() {
            hull.push(Section(area, draw(&text)?));
        }
        let mut long_tall = tall_walls(7, 15, 6);
        for y in 1..=7 {
            long_tall += &format!("3 {y} 7 4 {y} 8 {}\n", if matches!(y, 2 | 6) { "lamp" } else { "d" });
        }
        Ok(Self {
            data,
            bricks: state(data, "prismarine_bricks")?,
            sponge: state(data, "wet_sponge")?,
            hull,
            skirt: draw(&skirt())?,
            rooms: Rooms {
                entry: draw(ENTRY_ROOM)?,
                core: draw(&core())?,
                penthouse: draw(PENTHOUSE)?,
                wings: [draw(FIRST_WING)?, draw(SECOND_WING)?],
                simple: [draw(CORNERS)?, draw(COLUMNS)?, draw(BANDS)?],
                pillar: draw("3 1 3 4 1 4 l; 3 2 3 4 2 4 g; 3 3 3 4 3 4 l")?,
                top: draw(BANDS)?,
                long: draw(LONG_ROOM)?,
                broad: draw(BROAD_ROOM)?,
                broad_tall: draw(&(tall_walls(15, 7, 15) + BROAD_TALL_ROOM))?,
                long_tall: draw(&long_tall)?,
                ring: draw(RING)?,
            },
        })
    }
}
