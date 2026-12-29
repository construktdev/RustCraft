//! Which biome is where, and how warm is it there?

use rc_data::raw::Worldgen;
use sha2::{Digest, Sha256};

use super::noise::Simplex;
use super::random::Random;
use super::values::{flag, float};
use super::{MIN_Y, SEA_LEVEL};

/// Biomes are defined in cubes with an edge length of four blocks.
pub const CELLS: usize = 4 * 96 * 4;

/// Biomes of a chunk, y runs fastest, then x, then z.
pub type Biomes = [u8; CELLS];

pub const fn cell(x: i32, y: i32, z: i32) -> usize {
    (y + (x + z * 4) * 96) as usize
}

/// Set of biomes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BiomeSet(pub u128);

impl BiomeSet {
    pub const fn contains(self, biome: u8) -> bool {
        self.0 >> biome & 1 != 0
    }

    pub const fn insert(&mut self, biome: u8) {
        self.0 |= 1 << biome;
    }

    pub fn iter(self) -> impl Iterator<Item = u8> {
        (0..128).filter(move |b| self.contains(*b))
    }
}

type Limits = [[i32; 2]; 7];

#[derive(Clone, Debug)]
struct Node {
    limits: Limits,
    /// Children are stored consecutively. A leaf has none.
    first: u32,
    count: u32,
    biome: u8,
}

impl Node {
    #[inline]
    fn distance(&self, target: &[i32; 7]) -> i64 {
        self.limits.iter().zip(target).fold(0, |sum, ([min, max], at)| {
            let gap = i64::from((at - max).max(min - at).max(0));
            sum + gap * gap
        })
    }
}

/// Search tree over the climate ranges of all biomes. If two are equally close, the layout of the
/// tree decides, so it has to be built like the game's.
#[derive(Clone, Debug)]
pub struct BiomeTree(Vec<Node>);

struct Branch {
    limits: Limits,
    biome: u8,
    children: Vec<Branch>,
}

const WIDTH: usize = 19;

impl Branch {
    fn group(children: Vec<Self>) -> Self {
        let mut limits = children[0].limits;
        for child in &children[1..] {
            for (a, b) in limits.iter_mut().zip(child.limits) {
                *a = [a[0].min(b[0]), a[1].max(b[1])];
            }
        }
        Self { limits, biome: 0, children }
    }

    fn center(&self, axis: usize) -> i32 {
        (self.limits[axis][0] + self.limits[axis][1]) / 2
    }

    fn sort(list: &mut [Self], axis: usize, absolute: bool) {
        list.sort_by_cached_key(|b| {
            std::array::from_fn::<_, 7, _>(|i| {
                let center = b.center((axis + i) % 7);
                if absolute { center.abs() } else { center }
            })
        });
    }

    fn build(mut children: Vec<Self>) -> Self {
        if children.len() == 1 {
            return children.remove(0);
        }
        if children.len() <= WIDTH {
            children.sort_by_key(|b| (0..7).map(|axis| i64::from(b.center(axis).abs())).sum::<i64>());
            return Self::group(children);
        }
        let mut size = WIDTH;
        while size * WIDTH < children.len() {
            size *= WIDTH;
        }
        // Splits along the axis on which the parts together are narrowest.
        let mut best = (i64::MAX, 0, Vec::new());
        for axis in 0..7 {
            Self::sort(&mut children, axis, false);
            let cost = children
                .chunks(size)
                .map(|part| {
                    (0..7)
                        .map(|a| {
                            let min = part.iter().map(|b| b.limits[a][0]).min().unwrap_or(0);
                            let max = part.iter().map(|b| b.limits[a][1]).max().unwrap_or(0);
                            i64::from((max - min).abs())
                        })
                        .sum::<i64>()
                })
                .sum();
            if cost < best.0 {
                best = (cost, axis, children.iter().map(Self::shallow).collect());
            }
        }
        let (_, axis, ordered) = best;
        let mut rest = ordered.into_iter();
        let mut parts = Vec::new();
        loop {
            let part: Vec<Self> = rest.by_ref().take(size).collect();
            if part.is_empty() {
                break;
            }
            parts.push(Self::group(part));
        }
        Self::sort(&mut parts, axis, true);
        Self::group(parts.into_iter().map(|part| Self::build(part.children)).collect())
    }

    /// Copy of a leaf. Only leaves are ever split up.
    fn shallow(&self) -> Self {
        Self { limits: self.limits, biome: self.biome, children: Vec::new() }
    }

    fn store(self, at: usize, nodes: &mut Vec<Node>) {
        nodes[at] = Node {
            limits: self.limits,
            first: nodes.len() as u32,
            count: self.children.len() as u32,
            biome: self.biome,
        };
        let first = nodes.len();
        let empty = Node { limits: self.limits, first: 0, count: 0, biome: 0 };
        nodes.resize(first + self.children.len(), empty);
        for (i, child) in self.children.into_iter().enumerate() {
            child.store(first + i, nodes);
        }
    }
}

impl BiomeTree {
    pub fn new(climate: &[(u16, [i32; 13])]) -> Result<Self, String> {
        let leaves: Vec<Branch> = climate
            .iter()
            .map(|(biome, v)| Branch {
                limits: std::array::from_fn(|i| if i < 6 { [v[i * 2], v[i * 2 + 1]] } else { [v[12]; 2] }),
                biome: *biome as u8,
                children: Vec::new(),
            })
            .collect();
        if leaves.is_empty() {
            return Err("The climate table is empty".to_owned());
        }
        let root = Branch::build(leaves);
        let mut nodes = vec![Node { limits: root.limits, first: 0, count: 0, biome: 0 }];
        root.store(0, &mut nodes);
        Ok(Self(nodes))
    }

    /// Searches for the closest biome. `last` is the previous hit, it shortens the search and wins
    /// ties.
    pub fn find(&self, climate: [f32; 6], last: &mut Option<u32>) -> u8 {
        let target = std::array::from_fn(|i| climate.get(i).map_or(0, |v| (v * 10_000.0) as i32));
        let mut best = last.map_or((i64::MAX, 0), |at| (self.0[at as usize].distance(&target), at));
        self.search(0, &target, &mut best);
        *last = Some(best.1);
        self.0[best.1 as usize].biome
    }

    fn search(&self, at: u32, target: &[i32; 7], best: &mut (i64, u32)) {
        let node = &self.0[at as usize];
        if node.count == 0 {
            *best = (node.distance(target), at);
        }
        for child in node.first..node.first + node.count {
            let distance = self.0[child as usize].distance(target);
            if distance < best.0 {
                if self.0[child as usize].count == 0 {
                    *best = (distance, child);
                } else {
                    self.search(child, target, best);
                }
            }
        }
    }
}

/// Jitters the biome borders so that they do not run along multiples of four.
#[derive(Clone, Copy, Debug)]
pub struct Zoom(i64);

impl Zoom {
    pub fn new(seed: i64) -> Self {
        let hash = Sha256::digest(seed.to_le_bytes());
        Self(i64::from_le_bytes(std::array::from_fn(|i| hash[i])))
    }

    /// Biome at a block, `at` returns the biome of a four-block cube.
    pub fn biome(self, x: i32, y: i32, z: i32, at: impl Fn(i32, i32, i32) -> u8) -> u8 {
        let origin = [x - 2, y - 2, z - 2];
        let base = origin.map(|v| v >> 2);
        let inner = origin.map(|v| f64::from(v & 3) / 4.0);
        let corners: [u8; 8] = std::array::from_fn(|i| {
            at(base[0] + (i as i32 >> 2), base[1] + (i as i32 >> 1 & 1), base[2] + (i as i32 & 1))
        });
        // Usually there is nothing to decide.
        if corners[1..] == corners[..7] {
            return corners[0];
        }
        let mut best = (f64::INFINITY, 0);
        for (i, biome) in corners.iter().enumerate() {
            let step = [i as i32 >> 2, i as i32 >> 1 & 1, i as i32 & 1];
            let at: [i32; 3] = std::array::from_fn(|a| base[a] + step[a]);
            let gap = std::array::from_fn(|a| inner[a] - f64::from(step[a]));
            let distance = self.distance(at, gap);
            if distance < best.0 {
                best = (distance, *biome);
            }
        }
        best.1
    }

    fn distance(self, at: [i32; 3], gap: [f64; 3]) -> f64 {
        let next = |r: i64, c: i64| {
            r.wrapping_mul(r.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407))
                .wrapping_add(c)
        };
        let wobble = |r: i64| (f64::from((r >> 24).rem_euclid(1024) as i32) / 1024.0 - 0.5) * 0.9;
        let first = at.iter().chain(&at).fold(self.0, |r, c| next(r, i64::from(*c)));
        let second = next(first, self.0);
        let third = next(second, self.0);
        let [x, y, z] = [gap[0] + wobble(first), gap[1] + wobble(second), gap[2] + wobble(third)];
        z * z + y * y + x * x
    }
}

/// Biomes of a chunk and its eight neighbors.
pub struct Area<'a> {
    chunks: [&'a Biomes; 9],
    /// Smallest four-block cube of the window
    x: i32,
    z: i32,
    zoom: Zoom,
}

impl<'a> Area<'a> {
    /// `chunks` row by row in z, within that in x. `x` and `z` denote the middle chunk.
    pub fn new(chunks: [&'a Biomes; 9], x: i32, z: i32, zoom: Zoom) -> Self {
        Self { chunks, x: (x - 1) * 4, z: (z - 1) * 4, zoom }
    }

    pub fn cell(&self, x: i32, y: i32, z: i32) -> u8 {
        let (x, z) = ((x - self.x).clamp(0, 11), (z - self.z).clamp(0, 11));
        let y = (y - (MIN_Y >> 2)).clamp(0, 95);
        self.chunks[(x >> 2) as usize + (z >> 2) as usize * 3][cell(x & 3, y, z & 3)]
    }

    pub fn block(&self, x: i32, y: i32, z: i32) -> u8 {
        self.zoom.biome(x, y, z, |x, y, z| self.cell(x, y, z))
    }

    /// All biomes that occur in this window.
    pub fn present(&self) -> BiomeSet {
        let mut set = BiomeSet::default();
        for biome in self.chunks.iter().flat_map(|c| c.iter()) {
            set.insert(*biome);
        }
        set
    }
}

#[derive(Clone, Copy, Debug)]
struct Weather {
    temperature: f32,
    /// Frozen seas with open patches in between
    patchy: bool,
    wet: bool,
}

/// Temperature by biome, height and position. Does not depend on the seed.
#[derive(Clone, Debug)]
pub struct Temperatures {
    biomes: Vec<Weather>,
    height: Simplex,
    patches: [Simplex; 3],
    /// General noise, also for the density of vegetation
    pub variety: Simplex,
}

impl Temperatures {
    pub fn new(worldgen: &Worldgen) -> Result<Self, String> {
        let biomes = worldgen
            .section("biome")?
            .values()
            .map(|json| {
                Ok(Weather {
                    temperature: float(json, "temperature")?,
                    patchy: json["temperature_modifier"] == "frozen",
                    wet: flag(json, "has_precipitation"),
                })
            })
            .collect::<Result<_, String>>()?;
        let mut patches = Random::linear(3456);
        Ok(Self {
            biomes,
            height: Simplex::new(&mut Random::linear(1234)),
            patches: std::array::from_fn(|_| Simplex::new(&mut patches)),
            variety: Simplex::new(&mut Random::linear(2345)),
        })
    }

    pub fn at(&self, biome: u8, x: i32, y: i32, z: i32) -> f32 {
        let weather = self.biomes[usize::from(biome)];
        let mut base = weather.temperature;
        let (fx, fz) = (f64::from(x), f64::from(z));
        if weather.patchy {
            let large = self
                .patches
                .iter()
                .zip([(1.0, 0.142_857_15), (0.5, 0.285_714_3), (0.25, 0.571_428_6)])
                .fold(0.0f32, |sum, (noise, (scale, weight))| {
                    sum + weight * noise.at(fx * 0.05 * scale, fz * 0.05 * scale)
                });
            let edge = f64::from(self.variety.at(fx * 0.2, fz * 0.2));
            if f64::from(large * 7.0) + edge < 0.3 && f64::from(self.variety.at(fx * 0.09, fz * 0.09)) < 0.8 {
                base = 0.2;
            }
        }
        let line = SEA_LEVEL + 17;
        if y <= line {
            return base;
        }
        let bumps = self.height.at(f64::from(x as f32 / 8.0), f64::from(z as f32 / 8.0)) * 8.0;
        base - (bumps + y as f32 - line as f32) * 0.05 / 40.0
    }

    /// Does snow fall here instead of rain?
    pub fn is_cold(&self, biome: u8, x: i32, y: i32, z: i32) -> bool {
        self.at(biome, x, y, z) < 0.15
    }

    /// Does rain fall here in bad weather?
    pub fn rains(&self, biome: u8, x: i32, y: i32, z: i32) -> bool {
        self.biomes[usize::from(biome)].wet && !self.is_cold(biome, x, y, z)
    }

    pub fn snows(&self, biome: u8, x: i32, y: i32, z: i32) -> bool {
        self.biomes[usize::from(biome)].wet && self.is_cold(biome, x, y, z)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniform_surroundings_need_no_decision() {
        let zoom = Zoom::new(42);
        assert_eq!(zoom.biome(5, 70, -9, |_, _, _| 7), 7);
        let mixed = |x: i32, _: i32, _: i32| u8::from(x > 0);
        assert_eq!(zoom.biome(-40, 0, 0, mixed), 0);
        assert_eq!(zoom.biome(40, 0, 0, mixed), 1);
    }
}
