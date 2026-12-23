//! Wegfindung am Boden: der guenstigste Weg ueber begehbare Felder.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rc_protocol::BlockPos;
use rustc_hash::FxHashMap;

use crate::blocks::{Hazard, Tables};
use crate::motion::Aabb;
use crate::world::World;

/// Mehr Felder sieht sich ein Tier fuer einen Weg nicht an.
const MAX_FIELDS: usize = 500;
/// Aufwand je Feld, waagerecht und schraeg
const STRAIGHT: u32 = 10;
const SLANTED: u32 = 14;
const WATER: u32 = 80;
/// Hoeher als eine Stufe springt nichts.
const LEAP: f32 = 1.125;

pub struct Walker {
    pub width: f64,
    pub height: f64,
    /// Wasser ist kein Hindernis.
    pub swims: bool,
    pub fireproof: bool,
    /// So tief springt es hinab.
    pub drop: i32,
}

impl World {
    /// Hoechste feste Stelle in diesem Feld, 0 wenn es frei ist.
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

    /// Aufwand, in diesem Feld zu stehen, `None` wenn es nicht geht.
    fn standing(&self, tables: &Tables, walker: &Walker, pos: BlockPos) -> Option<u32> {
        let below = pos.offset(0, -1, 0);
        let wet = self.data.fluid[usize::from(self.block(pos))] == 1;
        let own = self.top(pos);
        let under = self.top(below);
        // Zaeune und Mauern ragen ueber ihr Feld hinaus, darauf laeuft niemand.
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

    /// Wohin ein Schritt in diese Spalte fuehrt: gerade, eine Stufe hoch oder hinab.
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

    /// Weg von `from` nach `to`. Ist das Ziel nicht zu erreichen, endet er so nah wie moeglich.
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

    /// Standfeld nahe `pos`, von dem ein Weg beginnen kann.
    pub fn footing(&self, tables: &Tables, walker: &Walker, pos: BlockPos) -> Option<BlockPos> {
        (0..4)
            .map(|d| pos.offset(0, -d, 0))
            .chain([pos.offset(0, 1, 0)])
            .find(|p| self.standing(tables, walker, *p).is_some())
    }
}
