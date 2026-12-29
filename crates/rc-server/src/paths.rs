//! Pathfinding on the ground: the cheapest path over walkable cells.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rc_protocol::BlockPos;
use rustc_hash::FxHashMap;

use crate::blocks::{Hazard, Tables};
use crate::motion::Aabb;
use crate::world::World;

/// An animal does not look at more cells than this for a path.
const MAX_FIELDS: usize = 500;
/// Cost per cell, straight and diagonal
const STRAIGHT: u32 = 10;
const SLANTED: u32 = 14;
const WATER: u32 = 80;
/// Nothing jumps higher than one step.
const LEAP: f32 = 1.125;

pub struct Walker {
    pub width: f64,
    pub height: f64,
    /// Water is no obstacle.
    pub swims: bool,
    /// Lava carries it.
    pub treads: bool,
    pub fireproof: bool,
    /// It jumps down this far.
    pub drop: i32,
}

impl World {
    /// Highest solid point in this cell, 0 if it is free.
    fn top(&self, pos: BlockPos) -> f32 {
        self.data.collision(self.block(pos)).iter().map(|b| b[4]).fold(0.0, f32::max)
    }

    fn deadly(&self, tables: &Tables, pos: BlockPos, fireproof: bool) -> bool {
        let state = self.block(pos);
        let hazard = tables.of(self.data, state).hazard;
        match hazard {
            _ if self.data.fluid[usize::from(state)] == 2 => !fireproof,
            Hazard::None => false,
            Hazard::Fire | Hazard::Campfire | Hazard::Magma => !fireproof,
            Hazard::Cactus | Hazard::Berries => true,
        }
    }

    /// Cost of standing in this cell, `None` if that is impossible.
    fn standing(&self, tables: &Tables, walker: &Walker, pos: BlockPos) -> Option<u32> {
        let lava = |pos: BlockPos| self.data.fluid[usize::from(self.block(pos))] == 2;
        if walker.treads && lava(pos) && !lava(pos.offset(0, 1, 0)) {
            let place = [f64::from(pos.x) + 0.5, f64::from(pos.y) + 0.51, f64::from(pos.z) + 0.5];
            let body = Aabb::standing(place, walker.width.min(1.9) - 0.02, walker.height - 0.02);
            return (!self.collides(body)).then_some(0);
        }
        let below = pos.offset(0, -1, 0);
        let wet = self.data.fluid[usize::from(self.block(pos))] == 1;
        let own = self.top(pos);
        let under = self.top(below);
        // Fences and walls extend above their cell, nobody walks on them.
        let firm = own > 0.0 && own <= 0.6 || under > 0.6 && under <= 1.0;
        if !(firm || wet) || own > 0.6 || under > 1.0 {
            return None;
        }
        if self.deadly(tables, pos, walker.fireproof) || !wet && self.deadly(tables, below, walker.fireproof) {
            return None;
        }
        let floor = f64::from(pos.y) + f64::from(own);
        let body = Aabb::standing(
            [f64::from(pos.x) + 0.5, floor + 0.01, f64::from(pos.z) + 0.5],
            walker.width.min(1.9) - 0.02,
            walker.height - 0.02,
        );
        (!self.collides(body)).then_some(if wet && !walker.swims { WATER } else { 0 })
    }

    /// Where a step into this column leads: level, one step up or down.
    fn stride(&self, tables: &Tables, walker: &Walker, from: BlockPos, x: i32, z: i32) -> Option<(BlockPos, u32)> {
        let level = BlockPos::new(x, from.y, z);
        if let Some(cost) = self.standing(tables, walker, level) {
            return Some((level, cost));
        }
        if self.top(level) > 0.0 {
            let up = level.offset(0, 1, 0);
            let rise = self.top(level).max(1.0) + self.top(up) - self.top(from);
            let roomy = self.top(from.offset(0, walker.height.ceil() as i32, 0)) == 0.0;
            if rise <= LEAP && roomy {
                return Some((up, 5 + self.standing(tables, walker, up)?));
            }
            return None;
        }
        for depth in 1..=walker.drop {
            let down = level.offset(0, -depth, 0);
            if let Some(cost) = self.standing(tables, walker, down) {
                return Some((down, cost + 5 * depth as u32));
            }
            if self.top(down) > 0.0 {
                return None;
            }
        }
        None
    }

    /// Path from `from` to `to`. If the target cannot be reached, it ends as close as possible.
    pub fn route(&self, tables: &Tables, walker: &Walker, from: BlockPos, to: BlockPos) -> Vec<BlockPos> {
        let guess = |p: BlockPos| {
            let (x, z) = ((p.x - to.x).unsigned_abs(), (p.z - to.z).unsigned_abs());
            STRAIGHT * x.max(z) + (SLANTED - STRAIGHT) * x.min(z) + STRAIGHT * (p.y - to.y).unsigned_abs()
        };
        let key = |p: BlockPos| (p.x, p.y, p.z);
        let mut known: FxHashMap<(i32, i32, i32), (u32, BlockPos)> = FxHashMap::default();
        let mut open = BinaryHeap::new();
        known.insert(key(from), (0, from));
        open.push(Reverse((guess(from), 0, key(from))));
        let mut best = (guess(from), from);
        let mut seen = 0;
        while let Some(Reverse((_, cost, (x, y, z)))) = open.pop() {
            let here = BlockPos::new(x, y, z);
            if known.get(&key(here)).is_some_and(|(known, _)| *known < cost) {
                continue;
            }
            let left = guess(here);
            if left < best.0 {
                best = (left, here);
            }
            seen += 1;
            if left == 0 || seen > MAX_FIELDS {
                break;
            }
            let sides = [(1, 0), (0, 1), (-1, 0), (0, -1)];
            let straight = sides.map(|(dx, dz)| self.stride(tables, walker, here, x + dx, z + dz));
            let corner = |i: usize| {
                let (a, b) = (straight[i]?.0, straight[(i + 1) % 4]?.0);
                if a.y > here.y || b.y > here.y {
                    return None;
                }
                let (dx, dz) = (sides[i].0 + sides[(i + 1) % 4].0, sides[i].1 + sides[(i + 1) % 4].1);
                self.stride(tables, walker, here, x + dx, z + dz).filter(|(p, _)| p.y <= here.y)
            };
            let moves = (0..4).map(|i| (straight[i], STRAIGHT)).chain((0..4).map(|i| (corner(i), SLANTED)));
            for (step, length) in moves {
                let Some((next, extra)) = step else { continue };
                let total = cost + length + extra;
                if known.get(&key(next)).is_none_or(|(known, _)| total < *known) {
                    known.insert(key(next), (total, here));
                    open.push(Reverse((total + guess(next), total, key(next))));
                }
            }
        }
        let mut path = Vec::new();
        let mut at = best.1;
        while at != from {
            path.push(at);
            let Some((_, before)) = known.get(&key(at)) else { break };
            at = *before;
        }
        path.reverse();
        path
    }

    /// Standing cell near `pos` from which a path can begin.
    pub fn footing(&self, tables: &Tables, walker: &Walker, pos: BlockPos) -> Option<BlockPos> {
        (0..4)
            .map(|d| pos.offset(0, -d, 0))
            .chain([pos.offset(0, 1, 0)])
            .find(|p| self.standing(tables, walker, *p).is_some())
    }
}
