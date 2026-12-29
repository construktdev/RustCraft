//! Groundwater: caves can have water and lava levels of their own.
//!
//! Below the surface every grid cell has a center point with its own fluid level. Which one applies
//! is decided by the distance. Between different levels a wall remains standing.

use rustc_hash::FxHashMap;

use super::density::Context;
use super::noise::Volume;
use super::random::Positional;
use super::{Ground, LAVA_LEVEL, Router, SEA_LEVEL};
use crate::dim::Dim;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fluid {
    Air,
    Water,
    Lava,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Level {
    top: i32,
    fluid: Fluid,
}

impl Level {
    /// Without any local influence: lava at the very bottom, the sea above it.
    const fn global(y: i32) -> Self {
        if y < LAVA_LEVEL {
            Self { top: LAVA_LEVEL, fluid: Fluid::Lava }
        } else {
            Self { top: SEA_LEVEL, fluid: Fluid::Water }
        }
    }

    const fn at(self, y: i32) -> Fluid {
        if y < self.top { self.fluid } else { Fluid::Air }
    }
}

/// Far below the world, in other words without fluid
const DRY: i32 = -32_512;
/// From this ratio of distances on, fluid can start moving.
const RESTLESS: f64 = 1.0 - (144.0 - 100.0) / 25.0;

/// Offsets of the chunks whose surface limits the level
const AROUND: [(i32, i32); 13] =
    [(0, 0), (-2, -1), (-1, -1), (0, -1), (1, -1), (-3, 0), (-2, 0), (-1, 0), (1, 0), (-2, 1), (-1, 1), (0, 1), (1, 1)];

/// What fills the cavities of a dimension
pub enum Aquifer<'a> {
    Ground(Box<Groundwater<'a>>),
    /// Lava below this height, nothing above it
    Sea(i32),
}

impl<'a> Aquifer<'a> {
    pub fn new(router: &'a Router, seeds: Positional, context: &mut Context<'_>, volume: &Volume, dim: Dim) -> Self {
        match &router.ground {
            Some(ground) => Self::Ground(Box::new(Groundwater::new(ground, seeds, context, volume))),
            None => Self::Sea(dim.sea_level()),
        }
    }

    /// What fills a block of this density? `None` is stone. Also whether the fluid should start
    /// moving after loading.
    pub fn fill(&mut self, context: &mut Context<'_>, p: [i32; 3], density: f64) -> (Option<Fluid>, bool) {
        match self {
            _ if density > 0.0 => (None, false),
            Self::Ground(ground) => ground.fill(context, p, density),
            Self::Sea(level) => (Some(if p[1] < *level { Fluid::Lava } else { Fluid::Air }), false),
        }
    }
}

pub struct Groundwater<'a> {
    ground: &'a Ground,
    seeds: Positional,
    min: [i32; 3],
    size: [i32; 3],
    /// Center points and levels per grid cell, only determined when needed
    centers: Vec<Option<[i32; 3]>>,
    levels: Vec<Option<Level>>,
    /// Surface per column of four around the chunk
    surface: Vec<i32>,
    area: Volume,
    /// Individually determined surfaces outside of that
    outside: FxHashMap<(i32, i32), i32>,
    /// Above it the general level always applies.
    ceiling: i32,
}

fn nearness(a: i32, b: i32) -> f64 {
    1.0 - f64::from(b - a) / 25.0
}

fn stretch(value: f64, from: [f64; 2], to: [f64; 2]) -> f64 {
    let t = (value - from[0]) / (from[1] - from[0]);
    to[0] + t * (to[1] - to[0])
}

impl<'a> Groundwater<'a> {
    fn new(ground: &'a Ground, seeds: Positional, context: &mut Context<'_>, volume: &Volume) -> Self {
        let last = [0, 1, 2].map(|i| volume.last(i));
        let min = [(volume.min[0] - 5) >> 4, (volume.min[1] + 1).div_euclid(12) - 1, (volume.min[2] - 5) >> 4];
        let max = [((last[0] - 5) >> 4) + 1, (last[1] + 1).div_euclid(12) + 1, ((last[2] - 5) >> 4) + 1];
        let size = [0, 1, 2].map(|i| max[i] - min[i] + 1);
        let cells = (size[0] * size[1] * size[2]) as usize;

        let quarts = [0, 2].map(|i| (min[i] * 4, (max[i] * 16 + 9) >> 2));
        let [(x0, x1), (z0, z1)] = quarts;
        let area = Volume::new([x1 - x0 + 1, 1, z1 - z0 + 1], [x0 * 4, 0, z0 * 4], [4, 1, 4]);
        let heights = ground.surface.sample(context, &area);
        let surface: Vec<i32> = heights.iter().map(|h| h.floor() as i32).collect();
        context.give(heights);
        let highest = surface.iter().max().copied().unwrap_or(0) + 8;
        let ceiling = ((highest + 12).div_euclid(12) + 1) * 12 + 11 - 1;
        let (centers, levels) = (vec![None; cells], vec![None; cells]);
        Self { ground, seeds, min, size, centers, levels, surface, area, outside: FxHashMap::default(), ceiling }
    }

    fn fill(&mut self, context: &mut Context<'_>, p: [i32; 3], density: f64) -> (Option<Fluid>, bool) {
        let [x, y, z] = p;
        let global = Level::global(y).at(y);
        if y > self.ceiling || global == Fluid::Lava {
            return (Some(global), false);
        }

        let base = [(x - 5) >> 4, (y + 1).div_euclid(12), (z - 5) >> 4];
        let mut near = [(i32::MAX, 0usize); 4];
        for dx in 0..=1 {
            for dy in -1..=1 {
                for dz in 0..=1 {
                    let index = self.index([base[0] + dx, base[1] + dy, base[2] + dz]);
                    let center = self.center(index);
                    let distance = [0, 1, 2].iter().map(|i| (center[*i] - p[*i]).pow(2)).sum::<i32>();
                    if let Some(rank) = near.iter().position(|n| n.0 >= distance) {
                        near[rank..].rotate_right(1);
                        near[rank] = (distance, index);
                    }
                }
            }
        }

        let first = self.level(context, near[0].1);
        let near12 = nearness(near[0].0, near[1].0);
        let fluid = first.at(y);
        if near12 <= 0.0 {
            return (Some(fluid), near12 >= RESTLESS && first != self.level(context, near[1].1));
        }
        if fluid == Fluid::Water && Level::global(y - 1).at(y - 1) == Fluid::Lava {
            return (Some(fluid), true);
        }
        let mut noise = None;
        let second = self.level(context, near[1].1);
        if density + near12 * self.pressure(context, p, &mut noise, first, second) > 0.0 {
            return (None, false);
        }
        let third = self.level(context, near[2].1);
        let near13 = nearness(near[0].0, near[2].0);
        if near13 > 0.0 && density + near12 * near13 * self.pressure(context, p, &mut noise, first, third) > 0.0 {
            return (None, false);
        }
        let near23 = nearness(near[1].0, near[2].0);
        if near23 > 0.0 && density + near12 * near23 * self.pressure(context, p, &mut noise, second, third) > 0.0 {
            return (None, false);
        }
        let restless = first != second
            || near23 >= RESTLESS && second != third
            || near13 >= RESTLESS && first != third
            || near13 >= RESTLESS
                && nearness(near[0].0, near[3].0) >= RESTLESS
                && first != self.level(context, near[3].1);
        (Some(fluid), restless)
    }

    fn index(&self, cell: [i32; 3]) -> usize {
        let [x, y, z] = [0, 1, 2].map(|i| cell[i] - self.min[i]);
        ((y * self.size[2] + z) * self.size[0] + x) as usize
    }

    fn center(&mut self, index: usize) -> [i32; 3] {
        if let Some(center) = self.centers[index] {
            return center;
        }
        let i = index as i32;
        let x = i % self.size[0] + self.min[0];
        let z = i / self.size[0] % self.size[2] + self.min[2];
        let y = i / self.size[0] / self.size[2] + self.min[1];
        let mut random = self.seeds.at(x, y, z);
        let center = [x * 16 + random.below(10), y * 12 + random.below(9), z * 16 + random.below(10)];
        self.centers[index] = Some(center);
        center
    }

    fn level(&mut self, context: &mut Context<'_>, index: usize) -> Level {
        if let Some(level) = self.levels[index] {
            return level;
        }
        let center = self.center(index);
        let level = self.find_level(context, center);
        self.levels[index] = Some(level);
        level
    }

    /// Pressure of the wall between two levels. The noise applies to all three pairs.
    fn pressure(&self, context: &mut Context<'_>, p: [i32; 3], noise: &mut Option<f64>, a: Level, b: Level) -> f64 {
        let y = p[1];
        if matches!((a.at(y), b.at(y)), (Fluid::Lava, Fluid::Water) | (Fluid::Water, Fluid::Lava)) {
            return 2.0;
        }
        let gap = (a.top - b.top).abs();
        if gap == 0 {
            return 0.0;
        }
        let above = f64::from(y) + 0.5 - 0.5 * f64::from(a.top + b.top);
        let inside = f64::from(gap) / 2.0 - above.abs();
        let slope = if above > 0.0 {
            if inside > 0.0 { inside / 1.5 } else { inside / 2.5 }
        } else {
            let inside = 3.0 + inside;
            if inside > 0.0 { inside / 3.0 } else { inside / 10.0 }
        };
        let bumps = if (-2.0..=2.0).contains(&slope) {
            *noise.get_or_insert_with(|| f64::from(self.ground.barrier.at(context, p[0], p[1], p[2])))
        } else {
            0.0
        };
        2.0 * (bumps + slope)
    }

    fn surface_at(&mut self, context: &mut Context<'_>, x: i32, z: i32) -> i32 {
        let (x, z) = (x & !3, z & !3);
        match self.area.index_of([x, 0, z]) {
            Some(index) => self.surface[index],
            None => {
                *self.outside.entry((x, z)).or_insert_with(|| self.ground.surface.at(context, x, 0, z).floor() as i32)
            }
        }
    }

    fn find_level(&mut self, context: &mut Context<'_>, [x, y, z]: [i32; 3]) -> Level {
        let global = Level::global(y);
        let mut lowest = i32::MAX;
        let mut submerged = false;
        for (dx, dz) in AROUND {
            let surface = self.surface_at(context, x + dx * 16, z + dz * 16);
            let ground = surface + 8;
            let center = (dx, dz) == (0, 0);
            if center && y - 12 > ground {
                return global;
            }
            let emerges = y + 12 > ground;
            if emerges || center {
                let above = Level::global(ground);
                if above.at(ground) != Fluid::Air {
                    submerged |= center;
                    if emerges {
                        return above;
                    }
                }
            }
            lowest = lowest.min(surface);
        }

        let top = self.find_top(context, [x, y, z], global, lowest, submerged);
        let mut fluid = global.fluid;
        if top <= -10 && top != DRY && fluid != Fluid::Lava {
            let [cx, cy, cz] = [x.div_euclid(64), y.div_euclid(40), z.div_euclid(64)];
            if f64::from(self.ground.lava.at(context, cx, cy, cz)).abs() > 0.3 {
                fluid = Fluid::Lava;
            }
        }
        Level { top, fluid }
    }

    fn find_top(
        &self,
        context: &mut Context<'_>,
        [x, y, z]: [i32; 3],
        global: Level,
        lowest: i32,
        submerged: bool,
    ) -> i32 {
        if self.ground.exclusion.at(context, x, y, z) > 0.0 {
            return DRY;
        }
        let depth = f64::from(lowest + 8 - y);
        let factor = match submerged {
            true => stretch(depth.clamp(0.0, 64.0), [0.0, 64.0], [1.0, 0.0]),
            false => 0.0,
        };
        let flood = f64::from(self.ground.floodedness.at(context, x, y, z)).clamp(-1.0, 1.0);
        if flood - stretch(factor, [1.0, 0.0], [-0.3, 0.8]) > 0.0 {
            return global.top;
        }
        if flood - stretch(factor, [1.0, 0.0], [-0.8, 0.4]) <= 0.0 {
            return DRY;
        }
        let cell = y.div_euclid(40);
        let spread = self.ground.spread.at(context, x.div_euclid(16), cell, z.div_euclid(16)) * 10.0;
        let offset = (f64::from(spread) / 3.0).floor() as i32 * 3;
        lowest.min(cell * 40 + 20 + offset)
    }
}
