//! Pieces that are built block by block from a drawing instead of from a template.

use rc_data::GameData;
use rc_protocol::BlockPos;

use super::SEA_LEVEL;
use super::cells::Bounds;
use super::proto::RAW_FLOOR;
use super::random::Random;
use super::shape::{EAST, NORTH, SOUTH, WEST, axis};
use super::stone::{sealed, turn_chest};
use super::structure::Works;
use super::turn::{Flip, Turn};

type Result<T> = std::result::Result<T, String>;

/// Cuboid of size `size` for a piece facing this direction.
pub fn facing_box(p: BlockPos, facing: usize, [w, h, d]: [i32; 3]) -> Bounds {
    let (dx, dz) = if axis(facing) == 1 { (w, d) } else { (d, w) };
    Bounds { min: p, max: p.offset(dx - 1, h - 1, dz - 1) }
}

/// Cuboid in front of the opening at `foot`, extending in this direction. `side` and `up` shift it
/// sideways and in height.
pub fn ahead(foot: BlockPos, facing: usize, [side, up]: [i32; 2], [w, h, d]: [i32; 3]) -> Bounds {
    let min = match facing {
        NORTH => foot.offset(side, up, 1 - d),
        WEST => foot.offset(1 - d, up, side),
        SOUTH => foot.offset(side, up, 0),
        _ => foot.offset(0, up, side),
    };
    facing_box(min, facing, [w, h, d])
}

/// Position just in front of a side of the cuboid, `along` blocks from its start and `up` above the
/// floor.
pub const fn beyond(bounds: &Bounds, face: usize, along: i32, up: i32) -> BlockPos {
    let Bounds { min, max } = *bounds;
    match face {
        NORTH => BlockPos::new(min.x + along, min.y + up, min.z - 1),
        SOUTH => BlockPos::new(min.x + along, min.y + up, max.z + 1),
        WEST => BlockPos::new(min.x - 1, min.y + up, min.z + along),
        _ => BlockPos::new(max.x + 1, min.y + up, min.z + along),
    }
}

/// Drawing board of a piece: positions count from its corner and rotate with it.
pub struct Frame<'f, 'w, 'r> {
    pub works: &'f mut Works<'w, 'r>,
    pub bounds: Bounds,
    facing: Option<usize>,
    flip: Flip,
    turn: Turn,
    /// These states are not built over.
    pub spares: Option<&'f dyn Fn(u16) -> bool>,
}

impl<'f, 'w, 'r> Frame<'f, 'w, 'r> {
    pub const fn new(works: &'f mut Works<'w, 'r>, bounds: Bounds, facing: Option<usize>) -> Self {
        let (flip, turn) = match facing {
            Some(SOUTH) => (Flip::Sides, Turn::NONE),
            Some(WEST) => (Flip::Sides, Turn::RIGHT),
            Some(EAST) => (Flip::None, Turn::RIGHT),
            _ => (Flip::None, Turn::NONE),
        };
        Self { works, bounds, facing, flip, turn, spares: None }
    }

    pub const fn at(&self, x: i32, y: i32, z: i32) -> BlockPos {
        match self.facing {
            Some(facing) => Self::spot(&self.bounds, facing, x, y, z),
            None => BlockPos::new(x, y, z),
        }
    }

    /// Position in a cuboid facing this direction.
    pub const fn spot(bounds: &Bounds, facing: usize, x: i32, y: i32, z: i32) -> BlockPos {
        let Bounds { min, max } = *bounds;
        let (wx, wz) = match facing {
            NORTH => (min.x + x, max.z - z),
            SOUTH => (min.x + x, min.z + z),
            WEST => (max.x - z, min.z + x),
            _ => (min.x + z, min.z + x),
        };
        BlockPos::new(wx, min.y + y, wz)
    }

    pub fn inside(&self, p: BlockPos) -> bool {
        self.works.clip.contains(p)
    }

    /// Outside the building area everything counts as air.
    pub fn get(&self, x: i32, y: i32, z: i32) -> u16 {
        let p = self.at(x, y, z);
        if self.inside(p) { self.works.region.get(p) } else { self.works.region.tables.blocks.air }
    }

    pub fn is_air(&self, x: i32, y: i32, z: i32) -> bool {
        self.works.region.tables.data.is_air(self.get(x, y, z))
    }

    pub fn set(&mut self, state: u16, x: i32, y: i32, z: i32) {
        let p = self.at(x, y, z);
        if !self.inside(p) || self.spares.is_some_and(|spares| spares(self.works.region.get(p))) {
            return;
        }
        let region = &mut *self.works.region;
        let tables = region.tables;
        let state = tables.turns.turned(tables.turns.flipped(state, self.flip), self.turn);
        region.set(p, state);
        if tables.data.fluid[usize::from(state)] != 0 {
            region.flow(p);
        }
        if tables.rechecked.contains(tables.block(state)) {
            region.mark(p);
        }
    }

    /// Fills a cuboid and asks for every position what belongs there.
    pub fn each(&mut self, area: [i32; 6], mut choose: impl FnMut(&mut Self, [i32; 3], bool) -> Option<u16>) {
        let [x0, y0, z0, x1, y1, z1] = area;
        for y in y0..=y1 {
            for x in x0..=x1 {
                for z in z0..=z1 {
                    let edge = y == y0 || y == y1 || x == x0 || x == x1 || z == z0 || z == z1;
                    if let Some(state) = choose(self, [x, y, z], edge) {
                        self.set(state, x, y, z);
                    }
                }
            }
        }
    }

    pub fn hollow(&mut self, area: [i32; 6], edge: u16, fill: u16) {
        self.each(area, |_, _, outer| Some(if outer { edge } else { fill }));
    }

    pub fn fill(&mut self, area: [i32; 6], state: u16) {
        self.hollow(area, state, state);
    }

    /// Floods a cuboid up to sea level, above it stays air. Ice stays.
    pub fn flood(&mut self, area: [i32; 6]) {
        self.each(area, |frame, [x, y, z], _| frame.fluid_for(x, y, z));
    }

    fn fluid_for(&self, x: i32, y: i32, z: i32) -> Option<u16> {
        let tables = self.works.region.tables;
        let blocks = &tables.blocks;
        let state = self.get(x, y, z);
        let keeps = [blocks.water, blocks.ice, blocks.packed_ice, blocks.blue_ice];
        let kept = keeps.iter().any(|kept| tables.is(state, *kept));
        let above = self.at(x, y, z).y >= SEA_LEVEL;
        (!kept).then_some(if above { blocks.air } else { blocks.water })
    }

    /// Places the block only sometimes.
    pub fn maybe(&mut self, random: &mut Random, chance: f32, state: u16, x: i32, y: i32, z: i32) {
        if random.f32() < chance {
            self.set(state, x, y, z);
        }
    }

    /// Fills a cuboid with gaps, only below ground if desired.
    pub fn sprinkle(&mut self, random: &mut Random, chance: f32, area: [i32; 6], state: u16, buried: bool) {
        self.each(area, |frame, [x, y, z], _| {
            (random.f32() <= chance && (!buried || frame.is_buried(x, y, z))).then_some(state)
        });
    }

    /// Is the position below the terrain?
    pub fn is_buried(&self, x: i32, y: i32, z: i32) -> bool {
        let p = self.at(x, y + 1, z);
        self.inside(p) && p.y < self.works.region.height(RAW_FLOOR, p.x, p.z)
    }

    pub fn yields(&self, state: u16) -> bool {
        let tables = self.works.region.tables;
        tables.data.is_air(state) || tables.is_liquid(state) || tables.overbuilt.contains(tables.block(state))
    }

    /// Pillars down to solid ground.
    pub fn pillar_down(&mut self, state: u16, x: i32, y: i32, z: i32) {
        let mut p = self.at(x, y, z);
        if self.inside(p) {
            while self.yields(self.works.region.get(p)) && p.y > self.works.region.dim().min_y() + 1 {
                self.works.region.set(p, state);
                p.y -= 1;
            }
        }
    }

    pub fn chest(&mut self, random: &mut Random, x: i32, y: i32, z: i32, loot: &str) -> bool {
        let p = self.at(x, y, z);
        place_chest(self.works, random, p, loot)
    }

    pub fn dispenser(&mut self, random: &mut Random, state: u16, x: i32, y: i32, z: i32, loot: &str) {
        let p = self.at(x, y, z);
        let region = &self.works.region;
        if self.inside(p) && !region.tables.is(region.get(p), state) {
            self.set(state, x, y, z);
            self.works.region.furnish(p, sealed("dispenser", loot, random.long()));
        }
    }

    /// Places everything that is on the drawing.
    pub fn draw(&mut self, drawing: &Drawing, random: &mut Random) {
        self.draw_at(drawing, [0; 3], random);
    }

    /// Like [`Self::draw`], shifted by `origin`.
    pub fn draw_at(&mut self, drawing: &Drawing, origin: [i32; 3], random: &mut Random) {
        for step in &drawing.0 {
            let area = std::array::from_fn(|i| step.area[i] + origin[i % 3]);
            self.each(area, |frame, [x, y, z], edge| {
                let blocks = &frame.works.region.tables.blocks;
                let skip = match step.only {
                    Only::Everywhere => false,
                    Only::Solid => frame.is_air(x, y, z),
                    Only::Water => frame.get(x, y, z) != blocks.water,
                };
                if skip {
                    return None;
                }
                Some(match if edge { &step.edge } else { &step.fill } {
                    Paint::State(state) => *state,
                    Paint::Rubble([common, rare]) => {
                        if random.f32() < 0.4 {
                            *common
                        } else {
                            *rare
                        }
                    }
                    Paint::Masonry([whole, cracked, mossy, infested]) => match random.f32() {
                        x if x < 0.2 => *cracked,
                        x if x < 0.5 => *mossy,
                        x if x < 0.55 => *infested,
                        _ => *whole,
                    },
                    Paint::Flood => return frame.fluid_for(x, y, z),
                })
            });
        }
    }
}

/// Places a chest if there is none there yet.
pub fn place_chest(works: &mut Works<'_, '_>, random: &mut Random, p: BlockPos, loot: &str) -> bool {
    let region = &mut *works.region;
    let chest = region.tables.blocks.chest;
    if !works.clip.contains(p) || region.tables.is(region.get(p), chest) {
        return false;
    }
    let state = turn_chest(region, p, chest);
    region.set(p, state);
    region.furnish(p, sealed("chest", loot, random.long()));
    true
}

#[derive(Clone)]
enum Paint {
    State(u16),
    /// Cobblestone, partly mossy
    Rubble([u16; 2]),
    /// Stone bricks, partly cracked, mossy or infested
    Masonry([u16; 4]),
    /// Water up to sea level, air above it. Ice stays.
    Flood,
}

/// What a step of the drawing may replace.
#[derive(Clone, Copy)]
enum Only {
    Everywhere,
    Solid,
    Water,
}

struct Step {
    area: [i32; 6],
    edge: Paint,
    fill: Paint,
    only: Only,
}

/// Drawing of a piece. Every line names one position or two corners of a cuboid and the block,
/// optionally followed by a second one for the interior. `~` at the start leaves air alone, `^`
/// replaces only water. `%` stands for cobblestone, `#` for masonry and `=` for water.
pub struct Drawing(Vec<Step>);

impl Drawing {
    pub fn parse(data: &GameData, text: &str) -> Result<Self> {
        Self::with_names(data, &[], text)
    }

    /// Like [`Self::parse`], frequent blocks may be abbreviated here.
    pub fn with_names(data: &GameData, names: &[(&str, &str)], text: &str) -> Result<Self> {
        let paint = |name: &str| -> Result<Paint> {
            let name = names.iter().find(|(short, _)| *short == name).map_or(name, |(_, name)| name);
            let state = |name: &str| data.parse_state(name).ok_or_else(|| format!("Unknown block {name}"));
            Ok(match name {
                "%" => Paint::Rubble([state("cobblestone")?, state("mossy_cobblestone")?]),
                "#" => Paint::Masonry([
                    state("stone_bricks")?,
                    state("cracked_stone_bricks")?,
                    state("mossy_stone_bricks")?,
                    state("infested_stone_bricks")?,
                ]),
                "=" => Paint::Flood,
                name => Paint::State(state(name)?),
            })
        };
        let lines = text.split('\n').flat_map(|line| line.split(';')).map(str::trim).filter(|line| !line.is_empty());
        let steps = lines.map(|line| {
            let (only, rest) = match line.split_at(1) {
                ("~", rest) => (Only::Solid, rest),
                ("^", rest) => (Only::Water, rest),
                _ => (Only::Everywhere, line),
            };
            let mut numbers = Vec::new();
            let mut names = Vec::new();
            for word in rest.split_whitespace() {
                match word.parse::<i32>() {
                    Ok(number) => numbers.push(number),
                    Err(_) => names.push(paint(word)?),
                }
            }
            let area = match numbers[..] {
                [x, y, z] => [x, y, z, x, y, z],
                [x0, y0, z0, x1, y1, z1] => [x0, y0, z0, x1, y1, z1],
                _ => return Err(format!("Position expected: {line}")),
            };
            let edge = names.first().ok_or_else(|| format!("Block expected: {line}"))?.clone();
            let fill = names.last().unwrap_or(&edge).clone();
            Ok(Step { area, edge, fill, only })
        });
        steps.collect::<Result<_>>().map(Self)
    }
}
