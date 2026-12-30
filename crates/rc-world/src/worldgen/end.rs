//! Features that only exist in the End: pillars, gateways, small islands and chorus.

use rc_protocol::{BlockPos, Compound, Nbt};
use serde_json::Value;

use super::cells::block_box;
use super::feature::{Feature, Library};
use super::random::Random;
use super::region::Region;
use super::shape::{DOWN, HORIZONTAL, UP, opposite};
use super::values::flag;

type Result<T> = std::result::Result<T, String>;

/// Chorus plants that reach at most this far to the sides
const SPREAD: i32 = 8;

pub struct Chorus;

impl Chorus {
    /// Stem with connections to everything around it that belongs to the plant
    fn stem(region: &mut Region<'_>, p: BlockPos) {
        const SIDES: [&str; 6] = ["down", "up", "north", "south", "west", "east"];
        let tables = region.tables;
        let (plant, flower) = (tables.blocks.chorus_plant, tables.blocks.chorus_flower);
        let state = SIDES.iter().enumerate().fold(plant, |state, (face, side)| {
            let near = region.get(p.step(face));
            let joined = tables.is(near, plant)
                || tables.is(near, flower)
                || face == DOWN && tables.is(near, tables.blocks.end_stone);
            tables.data.with(state, side, if joined { "true" } else { "false" })
        });
        region.set(p, state);
    }

    fn is_free(region: &Region<'_>, p: BlockPos, except: Option<usize>) -> bool {
        HORIZONTAL.iter().all(|face| Some(*face) == except || region.is_air(p.step(*face)))
    }

    fn grow(region: &mut Region<'_>, random: &mut Random, p: BlockPos, start: BlockPos, depth: i32) {
        let height = random.below(4) + 1 + i32::from(depth == 0);
        for i in 1..=height {
            let next = p.offset(0, i, 0);
            if !Self::is_free(region, next, None) {
                return;
            }
            Self::stem(region, next);
            Self::stem(region, next.step(DOWN));
        }
        let top = p.offset(0, height, 0);
        let mut branched = false;
        if depth < 4 {
            for _ in 0..random.below(4) + i32::from(depth == 0) {
                let face = *random.pick(&HORIZONTAL);
                let next = top.step(face);
                if (next.x - start.x).abs() < SPREAD
                    && (next.z - start.z).abs() < SPREAD
                    && region.is_air(next)
                    && region.is_air(next.step(DOWN))
                    && Self::is_free(region, next, Some(opposite(face)))
                {
                    branched = true;
                    Self::stem(region, next);
                    Self::stem(region, top);
                    Self::grow(region, random, next, start, depth + 1);
                }
            }
        }
        if !branched {
            let tables = region.tables;
            region.set(top, tables.data.with(tables.blocks.chorus_flower, "age", "5"));
        }
    }
}

impl Feature for Chorus {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        if !region.is_air(p) || !region.tables.is(region.get(p.step(DOWN)), region.tables.blocks.end_stone) {
            return false;
        }
        Self::stem(region, p);
        Self::grow(region, random, p, p, 0);
        true
    }
}

/// Passage between the main island and the islands far out
pub struct Gateway {
    /// Missing if the exit is only searched for once someone passes.
    exit: Option<[i32; 3]>,
    exact: bool,
}

impl Gateway {
    pub fn parse(_: &mut Library<'_>, json: &Value) -> Result<Self> {
        let at = |i: usize| json["exit"][i].as_i64().map(|v| v as i32);
        let exit = at(0).zip(at(1)).zip(at(2)).map(|((x, y), z)| [x, y, z]);
        Ok(Self { exit, exact: flag(json, "exact") })
    }
}

/// The blocks of a gateway whose middle is at the origin: `Some(true)` is bedrock, `Some(false)` air
/// and `None` the passage itself.
pub fn gateway() -> impl Iterator<Item = (BlockPos, Option<bool>)> {
    block_box(BlockPos::new(-1, -2, -1), BlockPos::new(1, 2, 1)).map(|p| {
        let (same_x, same_z) = (p.x == 0, p.z == 0);
        let solid = match p.y.abs() {
            0 => false,
            1 => same_x || same_z,
            _ => same_x && same_z,
        };
        (p, (p != BlockPos::new(0, 0, 0)).then_some(solid))
    })
}

impl Feature for Gateway {
    fn place(&self, region: &mut Region<'_>, _: &mut Random, p: BlockPos) -> bool {
        let blocks = region.tables.blocks;
        for (by, part) in gateway() {
            let at = p.offset(by.x, by.y, by.z);
            region.set(
                at,
                match part {
                    Some(true) => blocks.bedrock,
                    Some(false) => blocks.air,
                    None => blocks.end_gateway,
                },
            );
        }
        let mut content = Compound::new().with("id", "minecraft:end_gateway").with("Age", Nbt::Long(0));
        if let Some(exit) = self.exit {
            content.put("exit_portal", Nbt::IntArray(exit.to_vec()));
        }
        if self.exact {
            content.put("ExactTeleport", true);
        }
        region.furnish(p, content);
        true
    }
}

/// Small lump of end stone that floats between the islands
pub struct Island;

impl Island {
    fn cells(random: &mut Random) -> Vec<BlockPos> {
        let mut out = Vec::new();
        let mut size = random.below(3) as f32 + 4.0;
        let mut y = 0;
        while size > 0.5 {
            let (low, high) = ((-size).floor() as i32, size.ceil() as i32);
            let layer = (low..=high).flat_map(|x| (low..=high).map(move |z| BlockPos::new(x, y, z)));
            out.extend(layer.filter(|p| (p.x * p.x + p.z * p.z) as f32 <= (size + 1.0) * (size + 1.0)));
            size -= random.below(2) as f32 + 0.5;
            y -= 1;
        }
        out
    }
}

/// The blocks of a small island, relative to the middle of its surface
pub fn island(seed: i64) -> Vec<BlockPos> {
    Island::cells(&mut Random::linear(seed))
}

impl Feature for Island {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        for by in Self::cells(random) {
            region.set(p.offset(by.x, by.y, by.z), region.tables.blocks.end_stone);
        }
        true
    }
}

/// Where travelers from the Overworld arrive
pub struct Platform;

impl Feature for Platform {
    fn place(&self, region: &mut Region<'_>, _: &mut Random, p: BlockPos) -> bool {
        let blocks = region.tables.blocks;
        for at in block_box(p.offset(-2, -1, -2), p.offset(2, 2, 2)) {
            region.set(at, if at.y < p.y { blocks.obsidian } else { blocks.air });
        }
        true
    }
}

/// Obsidian pillar on the main island with a crystal on top
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pillar {
    pub x: i32,
    pub z: i32,
    pub radius: i32,
    pub height: i32,
    /// Bars protect the crystal.
    pub guarded: bool,
}

impl Pillar {
    /// The ten pillars of the world with this seed
    pub fn all(seed: i64) -> [Self; 10] {
        use std::f64::consts::PI;
        let key = Random::linear(seed).long() & 0xFFFF;
        let mut sizes: [i32; 10] = std::array::from_fn(|i| i as i32);
        Random::linear(key).shuffle(&mut sizes);
        std::array::from_fn(|i| {
            let angle = 2.0 * (-PI + (PI / 10.0) * i as f64);
            let size = sizes[i];
            Self {
                x: (42.0 * angle.cos()).floor() as i32,
                z: (42.0 * angle.sin()).floor() as i32,
                radius: 2 + size / 3,
                height: 76 + size * 3,
                guarded: size == 1 || size == 2,
            }
        })
    }

    /// All positions this pillar decides about: `true` is obsidian, `false` air.
    pub fn blocks(self) -> impl Iterator<Item = (BlockPos, bool)> {
        let Self { x, z, radius, height, .. } = self;
        let around =
            block_box(BlockPos::new(x - radius, 0, z - radius), BlockPos::new(x + radius, height + 10, z + radius));
        around.filter_map(move |p| {
            let solid = p.y < height && (p.x - x).pow(2) + (p.z - z).pow(2) <= radius * radius + 1;
            (solid || p.y > 65).then_some((p, solid))
        })
    }

    /// The cage of a guarded pillar: position and the sides north, south, west and east to which the
    /// bars connect.
    pub fn cage(self) -> impl Iterator<Item = (BlockPos, [bool; 4])> {
        let base = BlockPos::new(self.x, self.height, self.z);
        let cells = block_box(BlockPos::new(-2, 0, -2), BlockPos::new(2, 3, 2)).filter(move |_| self.guarded);
        cells.filter_map(move |BlockPos { x, y, z }| {
            let (x_edge, z_edge) = (x.abs() == 2 || y == 3, z.abs() == 2 || y == 3);
            let sides = [x_edge && z != -2, x_edge && z != 2, z_edge && x != -2, z_edge && x != 2];
            (x_edge || z_edge).then_some((base.offset(x, y, z), sides))
        })
    }

    /// Position of the crystal
    pub fn top(self) -> [f64; 3] {
        [f64::from(self.x) + 0.5, f64::from(self.height + 1), f64::from(self.z) + 0.5]
    }
}

/// Order in which the gateways around the main island appear, the next one last
pub fn gateway_order(seed: i64) -> Vec<i32> {
    let mut order: Vec<i32> = (0..20).collect();
    Random::linear(seed).shuffle(&mut order);
    order
}

pub struct Pillars {
    pillars: [Pillar; 10],
    bars: u16,
    fire: u16,
}

impl Pillars {
    pub fn parse(library: &mut Library<'_>, _: &Value) -> Result<Self> {
        let state = |name: &str| library.data.parse_state(name).ok_or_else(|| format!("Unknown block {name}"));
        Ok(Self { pillars: Pillar::all(library.seed), bars: state("iron_bars")?, fire: state("fire")? })
    }
}

impl Feature for Pillars {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let blocks = region.tables.blocks;
        for pillar in self.pillars.iter().filter(|pillar| pillar.x >> 4 == p.x >> 4 && pillar.z >> 4 == p.z >> 4) {
            for (at, solid) in pillar.blocks() {
                region.set(at, if solid { blocks.obsidian } else { blocks.air });
            }
            for (at, sides) in pillar.cage() {
                let names = ["north", "south", "west", "east"];
                let state = names.iter().zip(sides).fold(self.bars, |state, (name, on)| {
                    region.tables.data.with(state, name, if on { "true" } else { "false" })
                });
                region.set(at, state);
            }
            let yaw = random.f32() * 360.0;
            let crystal = Compound::new()
                .with("id", "minecraft:end_crystal")
                .with("Rotation", Nbt::List(vec![Nbt::Float(yaw), Nbt::Float(0.0)]))
                .with("ShowBottom", true);
            region.invite(crystal, pillar.top());
            let top = BlockPos::new(pillar.x, pillar.height, pillar.z);
            region.set(top, blocks.bedrock);
            region.set(top.step(UP), self.fire);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pillars_stand_in_a_circle() {
        let pillars = Pillar::all(42);
        assert_eq!((pillars[0].x, pillars[0].z), (42, 0));
        let mut heights = pillars.map(|pillar| pillar.height);
        heights.sort_unstable();
        assert_eq!(heights, std::array::from_fn(|i| 76 + i as i32 * 3));
        assert_eq!(pillars.iter().filter(|pillar| pillar.guarded).count(), 2);
        let guarded = pillars.iter().find(|pillar| pillar.guarded).unwrap();
        assert_eq!(guarded.cage().count(), 16 * 3 + 25);
        assert_eq!(gateway().filter(|(_, part)| *part == Some(true)).count(), 2 + 2 * 5);
    }
}
