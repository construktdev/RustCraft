//! Caves and canyons that eat their way through finished rock.
//!
//! Every tunnel begins in a chunk and reaches at most eight further. A chunk therefore goes through
//! all starting points around it and remembers what of them arrives in it.

use std::f32::consts::{FRAC_PI_2, PI, TAU};
use std::sync::LazyLock;

use serde_json::Value;

use super::random::{Random, origin_random};
use super::values::{Floats, Heights, Ints, between, field, flag, float, int, kind};
use super::{HEIGHT, MIN_Y};
use crate::dim::Dim;

type Result<T> = std::result::Result<T, String>;

const RANGE: i32 = 8;
const REACH: i32 = 112;

/// The game computes trigonometric functions through a table, and tunnels follow it.
static SINE: LazyLock<Box<[f32]>> = LazyLock::new(|| (0..65_536).map(|i| (f64::from(i) / TURN).sin() as f32).collect());
const TURN: f64 = 10_430.378_350_470_453;

pub fn sin(angle: f64) -> f32 {
    SINE[((angle * TURN) as i64 & 0xFFFF) as usize]
}

pub fn cos(angle: f64) -> f32 {
    SINE[((angle * TURN + 16_384.0) as i64 & 0xFFFF) as usize]
}

/// Carved cells of a chunk, one bit per block, columns by x, then z.
pub struct Mask([[u64; 6]; 256]);

impl Mask {
    const fn new() -> Self {
        Self([[0; 6]; 256])
    }

    fn insert(&mut self, x: i32, y: i32, z: i32) {
        let bit = (y - MIN_Y) as usize;
        self.0[(x << 4 | z) as usize][bit / 64] |= 1 << (bit % 64);
    }

    /// Contiguous pieces as x, z, lowest and highest block.
    pub fn runs(&self) -> impl Iterator<Item = (i32, i32, i32, i32)> {
        self.0.iter().zip(0..).flat_map(|(bits, column)| {
            let mut y = 0;
            std::iter::from_fn(move || {
                let next = |from: usize, set: bool| {
                    let mut at = from;
                    while at < 384 {
                        let word = if set { bits[at / 64] } else { !bits[at / 64] } >> (at % 64);
                        if word != 0 {
                            return at + word.trailing_zeros() as usize;
                        }
                        at = (at / 64 + 1) * 64;
                    }
                    384
                };
                let start = next(y, true);
                if start >= 384 {
                    return None;
                }
                y = next(start, false).min(384);
                Some((column >> 4, column & 15, start as i32 + MIN_Y, y as i32 - 1 + MIN_Y))
            })
        })
    }
}

#[derive(Clone, Debug)]
pub struct Carver {
    probability: f32,
    y: Heights,
    shape: Shape,
}

#[derive(Clone, Debug)]
enum Shape {
    Cave {
        count: Ints,
        thickness: Floats,
        bulky: bool,
        room: Floats,
        wide: Floats,
        tall: Floats,
        start_tall: Floats,
        floor: Floats,
    },
    Canyon {
        pitch: Floats,
        distance: Floats,
        thickness: Floats,
        smoothness: i32,
        wide: Floats,
        edge: f32,
        center: f32,
        tall: Floats,
    },
}

/// A tunnel on its way.
#[derive(Clone, Copy)]
struct Path {
    at: [f64; 3],
    yaw: f32,
    pitch: f32,
    thickness: f32,
    step: i32,
    steps: i32,
}

impl Path {
    fn advance(&mut self) {
        let flat = cos(f64::from(self.pitch));
        self.at[0] += f64::from(cos(f64::from(self.yaw)) * flat);
        self.at[1] += f64::from(sin(f64::from(self.pitch)));
        self.at[2] += f64::from(sin(f64::from(self.yaw)) * flat);
    }

    fn radius(&self) -> f64 {
        1.5 + f64::from(sin(f64::from(PI * self.step as f32 / self.steps as f32)) * self.thickness)
    }
}

/// Random wobbling, dies down slowly.
fn sway(random: &mut Random, strength: f32) -> f32 {
    let a = random.f32();
    let b = random.f32();
    (a - b) * random.f32() * strength
}

/// What of the tunnels arrives in this chunk.
struct Target {
    x: i32,
    z: i32,
    /// Lowest and highest block that may be carved out
    limits: [i32; 2],
    mask: Mask,
}

impl Target {
    fn reachable(&self, path: &Path) -> bool {
        let dx = path.at[0] - f64::from(self.x + 8);
        let dz = path.at[2] - f64::from(self.z + 8);
        let left = f64::from(path.steps - path.step);
        let margin = f64::from(path.thickness + 2.0 + 16.0);
        dx * dx + dz * dz - left * left <= margin * margin
    }

    /// Carves out an ellipsoid. `spared` exempts places based on their position inside it.
    fn hollow(&mut self, at: [f64; 3], wide: f64, tall: f64, spared: impl Fn([f64; 3], i32) -> bool) {
        let [x, y, z] = at;
        let far = 16.0 + wide * 2.0;
        if (x - f64::from(self.x + 8)).abs() > far || (z - f64::from(self.z + 8)).abs() > far {
            return;
        }
        let floor = |v: f64| v.floor() as i32;
        let span =
            |center: f64, min: i32| (floor(center - wide) - min - 1).max(0)..=(floor(center + wide) - min).min(15);
        let low = (floor(y - tall) - 1).max(self.limits[0]);
        let high = (floor(y + tall) + 1).min(self.limits[1]);
        for ix in span(x, self.x) {
            let dx = (f64::from(self.x + ix) + 0.5 - x) / wide;
            for iz in span(z, self.z) {
                let dz = (f64::from(self.z + iz) + 0.5 - z) / wide;
                if dx * dx + dz * dz >= 1.0 {
                    continue;
                }
                for iy in low + 1..=high {
                    let dy = (f64::from(iy) - 0.5 - y) / tall;
                    if !spared([dx, dy, dz], iy) {
                        self.mask.insert(ix, iy, iz);
                    }
                }
            }
        }
    }
}

/// Collects everything that tunnels from the surroundings carve out in the chunk. `carvers` names
/// the kinds possible in each origin chunk.
pub fn carve<'c>(seed: i64, dim: Dim, x: i32, z: i32, mut carvers: impl FnMut(i32, i32) -> &'c [Carver]) -> Mask {
    let limits = [dim.min_y() + 1, dim.roof() - 1 - 7];
    let mut target = Target { x: x * 16, z: z * 16, limits, mask: Mask::new() };
    for sx in x - RANGE..=x + RANGE {
        for sz in z - RANGE..=z + RANGE {
            for (carver, index) in carvers(sx, sz).iter().zip(0..) {
                let mut random = origin_random(seed.wrapping_add(index), sx, sz);
                if random.f32() <= carver.probability {
                    carver.start(&mut random, sx * 16, sz * 16, &mut target);
                }
            }
        }
    }
    target.mask
}

impl Carver {
    pub fn parse(json: &Value, dim: Dim) -> Result<Self> {
        let floats = |json: &Value, key: &str| Floats::parse(field(json, key)?);
        let shape = match kind(json)? {
            "cave" | "nether_cave" => Shape::Cave {
                count: Ints::parse(field(json, "count")?)?,
                thickness: floats(json, "thickness")?,
                bulky: flag(json, "weird_thickness_bias"),
                room: floats(json, "room_vertical_radius_multiplier")?,
                wide: floats(json, "horizontal_radius_multiplier")?,
                tall: floats(json, "vertical_radius_multiplier")?,
                start_tall: match json.get("start_vertical_radius_multiplier") {
                    Some(json) => Floats::parse(json)?,
                    None => Floats::Const(1.0),
                },
                floor: floats(json, "floor_level")?,
            },
            "canyon" => {
                let shape = field(json, "shape")?;
                Shape::Canyon {
                    pitch: floats(json, "vertical_rotation")?,
                    distance: floats(shape, "distance_factor")?,
                    thickness: floats(shape, "thickness")?,
                    smoothness: int(shape, "width_smoothness")?,
                    wide: floats(shape, "horizontal_radius_factor")?,
                    edge: float(shape, "vertical_radius_default_factor")?,
                    center: float(shape, "vertical_radius_center_factor")?,
                    tall: floats(shape, "y_scale")?,
                }
            }
            other => return Err(format!("Unknown cave type {other}")),
        };
        Ok(Self { probability: float(json, "probability")?, y: Heights::parse(field(json, "y")?, dim)?, shape })
    }

    fn start(&self, random: &mut Random, x: i32, z: i32, target: &mut Target) {
        match &self.shape {
            Shape::Cave { count, .. } => {
                for _ in 0..count.get(random) {
                    self.start_cave(random, x, z, target);
                }
            }
            Shape::Canyon { .. } => self.start_canyon(random, x, z, target),
        }
    }

    fn origin(&self, random: &mut Random, x: i32, z: i32) -> [f64; 3] {
        let x = f64::from(x + random.below(16));
        let y = f64::from(self.y.get(random));
        [x, y, f64::from(z + random.below(16))]
    }

    fn start_cave(&self, random: &mut Random, x: i32, z: i32, target: &mut Target) {
        let Shape::Cave { thickness, bulky, room, wide, tall, start_tall, floor, .. } = &self.shape else { return };
        let at = self.origin(random, x, z);
        let [wide, tall, start_tall, floor] = [wide, tall, start_tall, floor].map(|f| f64::from(f.get(random)));
        let spared = |[dx, dy, dz]: [f64; 3], _: i32| dy <= floor || dx * dx + dy * dy + dz * dz >= 1.0;
        let mut tunnels = 1;
        if random.below(4) == 0 {
            let flat = f64::from(room.get(random));
            let size = 1.0 + random.f32() * 6.0;
            let radius = 1.5 + f64::from(sin(f64::from(FRAC_PI_2)) * size);
            target.hollow([at[0] + 1.0, at[1], at[2]], radius, radius * flat, spared);
            tunnels += random.below(4);
        }
        for _ in 0..tunnels {
            let yaw = random.f32() * TAU;
            let pitch = (random.f32() - 0.5) / 4.0;
            let mut size = thickness.get(random);
            if *bulky && random.below(10) == 0 {
                let a = random.f32();
                size *= a * random.f32() * 3.0 + 1.0;
            }
            let steps = REACH - random.below(REACH / 4);
            let path = Path { at, yaw, pitch, thickness: size, step: 0, steps };
            tunnel(random.long(), path, [wide, tall], start_tall, &spared, target);
        }
    }

    fn start_canyon(&self, random: &mut Random, x: i32, z: i32, target: &mut Target) {
        let Shape::Canyon { pitch, distance, thickness, smoothness, wide, edge, center, tall } = &self.shape else {
            return;
        };
        let at = self.origin(random, x, z);
        let yaw = random.f32() * TAU;
        let pitch = pitch.get(random);
        let flat = f64::from(tall.get(random));
        let thickness = thickness.get(random);
        let steps = (REACH as f32 * distance.get(random)) as i32;
        let mut path = Path { at, yaw, pitch, thickness, step: 0, steps };

        let mut random = Random::linear(random.long());
        let mut width = 1.0;
        let widths: Vec<f64> = (0..HEIGHT)
            .map(|y| {
                if y == 0 || random.below(*smoothness) == 0 {
                    let a = random.f32();
                    width = 1.0 + a * random.f32();
                }
                f64::from(width * width)
            })
            .collect();
        let (mut turn, mut tilt) = (0.0f32, 0.0f32);
        while path.step < steps {
            let radius = path.radius();
            let radius_wide = radius * f64::from(wide.get(&mut random));
            let middle = 1.0 - (0.5 - path.step as f32 / steps as f32).abs() * 2.0;
            let radius_tall =
                f64::from(edge + center * middle) * (radius * flat) * f64::from(between(&mut random, 0.75, 1.0));
            path.advance();
            path.pitch *= 0.7;
            path.pitch += tilt * 0.05;
            path.yaw += turn * 0.05;
            tilt *= 0.8;
            turn *= 0.5;
            tilt += sway(&mut random, 2.0);
            turn += sway(&mut random, 4.0);
            if random.below(4) != 0 {
                if !target.reachable(&path) {
                    return;
                }
                target.hollow(path.at, radius_wide, radius_tall, |[dx, dy, dz], y| {
                    (dx * dx + dz * dz) * widths[(y - MIN_Y - 1) as usize] + dy * dy / 6.0 >= 1.0
                });
            }
            path.step += 1;
        }
    }
}

fn tunnel(
    seed: i64,
    mut path: Path,
    scale: [f64; 2],
    flat: f64,
    spared: &impl Fn([f64; 3], i32) -> bool,
    target: &mut Target,
) {
    let mut random = Random::linear(seed);
    let fork = random.below(path.steps / 2) + path.steps / 4;
    let steep = random.below(6) == 0;
    let (mut turn, mut tilt) = (0.0f32, 0.0f32);
    while path.step < path.steps {
        let radius = path.radius();
        path.advance();
        path.pitch *= if steep { 0.92 } else { 0.7 };
        path.pitch += tilt * 0.1;
        path.yaw += turn * 0.1;
        tilt *= 0.9;
        turn *= 0.75;
        tilt += sway(&mut random, 2.0);
        turn += sway(&mut random, 4.0);
        if path.step == fork && path.thickness > 1.0 {
            for side in [-FRAC_PI_2, FRAC_PI_2] {
                let seed = random.long();
                let thickness = random.f32() * 0.5 + 0.5;
                let branch = Path { yaw: path.yaw + side, pitch: path.pitch / 3.0, thickness, ..path };
                tunnel(seed, branch, scale, 1.0, spared, target);
            }
            return;
        }
        if random.below(4) != 0 {
            if !target.reachable(&path) {
                return;
            }
            target.hollow(path.at, radius * scale[0], radius * flat * scale[1], spared);
        }
        path.step += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_reports_connected_runs() {
        let mut mask = Mask::new();
        for y in [-63, -62, 0, 1, 2, 312] {
            mask.insert(3, y, 5);
        }
        mask.insert(15, 63, 15);
        let runs: Vec<_> = mask.runs().collect();
        assert_eq!(runs, [(3, 5, -63, -62), (3, 5, 0, 2), (3, 5, 312, 312), (15, 15, 63, 63)]);
    }
}
