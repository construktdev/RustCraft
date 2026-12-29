//! Gradient noise of world generation.
//!
//! It is computed at individual points or in one go over a grid. The two ways round differently,
//! and the game sometimes uses one and sometimes the other. For the worlds to match, each has to
//! keep its own order of computation steps.

use serde_json::Value;

use super::random::Random;

/// Grid of sample points, y runs fastest, then x, then z.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Volume {
    pub size: [i32; 3],
    pub min: [i32; 3],
    pub step: [i32; 3],
}

impl Volume {
    pub const fn new(size: [i32; 3], min: [i32; 3], step: [i32; 3]) -> Self {
        Self { size, min, step }
    }

    pub const fn blocks(size: [i32; 3], min: [i32; 3]) -> Self {
        Self::new(size, min, [1, 1, 1])
    }

    pub const fn len(&self) -> usize {
        (self.size[0] * self.size[1] * self.size[2]) as usize
    }

    #[inline]
    pub const fn at(&self, axis: usize, index: i32) -> i32 {
        self.min[axis] + index * self.step[axis]
    }

    /// Last block the grid covers.
    #[inline]
    pub const fn last(&self, axis: usize) -> i32 {
        self.min[axis] + self.size[axis] * self.step[axis] - 1
    }

    #[inline]
    pub const fn index(&self, x: i32, y: i32, z: i32) -> usize {
        (y + (x + z * self.size[0]) * self.size[1]) as usize
    }

    /// Cell of a block, if it lies exactly on a sample point.
    pub fn index_of(&self, block: [i32; 3]) -> Option<usize> {
        let mut cell = [0; 3];
        for axis in 0..3 {
            let offset = block[axis] - self.min[axis];
            if offset < 0 || offset >= self.size[axis] * self.step[axis] || offset % self.step[axis] != 0 {
                return None;
            }
            cell[axis] = offset / self.step[axis];
        }
        Some(self.index(cell[0], cell[1], cell[2]))
    }
}

/// Largest number of sample points on top of each other.
const MAX_ROWS: usize = 512;

const GRADIENTS: [[f32; 3]; 16] = [
    [1.0, 1.0, 0.0],
    [-1.0, 1.0, 0.0],
    [1.0, -1.0, 0.0],
    [-1.0, -1.0, 0.0],
    [1.0, 0.0, 1.0],
    [-1.0, 0.0, 1.0],
    [1.0, 0.0, -1.0],
    [-1.0, 0.0, -1.0],
    [0.0, 1.0, 1.0],
    [0.0, -1.0, 1.0],
    [0.0, 1.0, -1.0],
    [0.0, -1.0, -1.0],
    [1.0, 1.0, 0.0],
    [0.0, -1.0, 1.0],
    [-1.0, 1.0, 0.0],
    [0.0, -1.0, -1.0],
];

#[inline(always)]
pub fn lerp(t: f32, a: f32, b: f32) -> f32 {
    a + t * (b - a)
}

/// Blends the eight corners of a cube, x fastest, then y, then z.
#[inline(always)]
pub fn lerp3(t: [f32; 3], corner: [f32; 8]) -> f32 {
    let [a, b, c, d, e, f, g, h] = corner;
    lerp(t[2], lerp(t[1], lerp(t[0], a, b), lerp(t[0], c, d)), lerp(t[1], lerp(t[0], e, f), lerp(t[0], g, h)))
}

#[inline(always)]
fn fade(t: f32) -> f32 {
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

/// Keeps coordinates far out in the range in which floating-point numbers are precise enough.
#[inline]
fn wrap(v: f64) -> f64 {
    const PERIOD: f64 = 33_554_432.0;
    const HALF: f64 = f64::from_bits(16_777_216f64.to_bits() - 1);
    if (-HALF..HALF).contains(&v) { v } else { v - (v / PERIOD + 0.5).floor() * PERIOD }
}

/// Integer and fractional part.
#[inline]
fn split(v: f64) -> (i32, f64) {
    let whole = v.floor();
    (whole as i32, v - whole)
}

#[derive(Clone, Debug)]
struct Lattice {
    perm: [u8; 256],
    offset: [f64; 3],
}

impl Lattice {
    fn new(random: &mut Random, spread: f64) -> Self {
        let offset = [random.f64() * spread, random.f64() * spread, random.f64() * spread];
        let mut perm: [u8; 256] = std::array::from_fn(|i| i as u8);
        for i in 0..256 {
            perm.swap(i, i + random.below(256 - i as i32) as usize);
        }
        Self { perm, offset }
    }

    #[inline(always)]
    fn hash(&self, v: i32) -> i32 {
        i32::from(self.perm[(v & 0xFF) as usize])
    }

    #[inline(always)]
    fn gradient(&self, v: i32) -> &[f32; 3] {
        &GRADIENTS[usize::from(self.perm[(v & 0xFF) as usize] & 15)]
    }

    /// Hash values of the four vertical edges of a cell.
    #[inline(always)]
    fn edges(&self, x0: i32, x1: i32, y: i32) -> [i32; 4] {
        [self.hash(x0 + y), self.hash(x1 + y), self.hash(x0 + y + 1), self.hash(x1 + y + 1)]
    }
}

/// A noise with a single wavelength.
#[derive(Clone, Debug)]
pub struct Perlin {
    lattice: Lattice,
    /// Step height to which the vertical coordinate snaps, 0 = continuous
    smear: f64,
}

/// One height in the grid: cell, position inside it and its weight.
struct Rows {
    cell: [i32; MAX_ROWS],
    inner: [f32; MAX_ROWS],
    weight: [f32; MAX_ROWS],
}

impl Perlin {
    pub fn new(random: &mut Random) -> Self {
        Self { lattice: Lattice::new(random, 256.0), smear: 0.0 }
    }

    fn smeared(random: &mut Random, smear: f64) -> Self {
        Self { lattice: Lattice::new(random, 256.0), smear }
    }

    /// Position within the cell, with steps pulled down to their lower edge.
    #[inline]
    fn settle(&self, raw: f64, inner: f64) -> f32 {
        if self.smear == 0.0 {
            return inner as f32;
        }
        let limit = if raw >= 0.0 && raw < inner { raw } else { inner };
        let step = (limit / self.smear + f64::from(1.0E-7f32)).floor() as i32;
        (inner - f64::from(step) * self.smear) as f32
    }

    pub fn at(&self, x: f64, y: f64, z: f64) -> f32 {
        let lattice = &self.lattice;
        let (cx, fx) = split(wrap(x) + lattice.offset[0]);
        let (cy, fy) = split(wrap(y) + lattice.offset[1]);
        let (cz, fz) = split(wrap(z) + lattice.offset[2]);
        let (x, z) = (fx as f32, fz as f32);
        let low = self.settle(y, fy);

        let edges = lattice.edges(lattice.hash(cx), lattice.hash(cx + 1), cy);
        let corner = std::array::from_fn(|i| {
            let g = lattice.gradient(edges[i & 3] + cz + (i >> 2) as i32);
            let dx = if i & 1 == 0 { x } else { x - 1.0 };
            let dy = if i & 2 == 0 { low } else { low - 1.0 };
            let dz = if i & 4 == 0 { z } else { z - 1.0 };
            g[0] * dx + g[1] * dy + g[2] * dz
        });
        lerp3([fade(x), fade(fy as f32), fade(z)], corner)
    }

    /// Adds the noise, weighted with `amplitude`, to every cell of the grid.
    fn add(&self, out: &mut [f32], volume: &Volume, scale: [f64; 2], amplitude: f32) {
        let lattice = &self.lattice;
        let rows = volume.size[1] as usize;
        assert!(rows <= MAX_ROWS && out.len() == volume.len());
        let mut table = Rows { cell: [0; MAX_ROWS], inner: [0.0; MAX_ROWS], weight: [0.0; MAX_ROWS] };
        for i in 0..rows {
            let raw = f64::from(volume.at(1, i as i32)) * scale[1];
            let (cell, inner) = split(wrap(raw) + lattice.offset[1]);
            table.cell[i] = cell;
            table.inner[i] = self.settle(raw, inner);
            table.weight[i] = fade(inner as f32);
        }

        let mut columns = out.chunks_exact_mut(rows);
        for iz in 0..volume.size[2] {
            let (cz, fz) = split(wrap(f64::from(volume.at(2, iz)) * scale[0]) + lattice.offset[2]);
            let z = fz as f32;
            let tz = fade(z);
            for ix in 0..volume.size[0] {
                let (cx, fx) = split(wrap(f64::from(volume.at(0, ix)) * scale[0]) + lattice.offset[0]);
                let x = fx as f32;
                let tx = fade(x);
                let (x0, x1) = (lattice.hash(cx), lattice.hash(cx + 1));
                let column = columns.next().expect("one column per sample point");

                // As long as the height stays in the same cell, nothing changes at the corners.
                let mut start = 0;
                while start < rows {
                    let cell = table.cell[start];
                    let mut end = start + 1;
                    while end < rows && table.cell[end] == cell {
                        end += 1;
                    }
                    let edges = lattice.edges(x0, x1, cell);
                    let mut flat = [0f32; 8];
                    let mut rise = [0f32; 8];
                    for i in 0..8 {
                        let g = lattice.gradient(edges[i & 3] + cz + (i >> 2) as i32);
                        let dx = if i & 1 == 0 { x } else { x - 1.0 };
                        let dz = if i & 4 == 0 { z } else { z - 1.0 };
                        flat[i] = g[0] * dx + g[2] * dz;
                        rise[i] = g[1];
                    }
                    let inner = &table.inner[start..end];
                    let weight = &table.weight[start..end];
                    for ((slot, low), ty) in column[start..end].iter_mut().zip(inner).zip(weight) {
                        let high = low - 1.0;
                        *slot += amplitude
                            * lerp3(
                                [tx, *ty, tz],
                                [
                                    flat[0] + rise[0] * low,
                                    flat[1] + rise[1] * low,
                                    flat[2] + rise[2] * high,
                                    flat[3] + rise[3] * high,
                                    flat[4] + rise[4] * low,
                                    flat[5] + rise[5] * low,
                                    flat[6] + rise[6] * high,
                                    flat[7] + rise[7] * high,
                                ],
                            );
                    }
                    start = end;
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
struct Layer {
    noise: Perlin,
    frequency: f64,
    amplitude: f32,
}

/// Superimposed noises of different wavelengths.
#[derive(Clone, Debug)]
pub struct Layers(Vec<Layer>);

impl Layers {
    /// Builds a noise from its description in the game data.
    pub fn parse(json: &Value, random: &mut Random) -> Result<Self, String> {
        let first = json["base_octave"].as_i64().ok_or("Noise without base_octave")? as i32;
        let count = json["octave_count"].as_i64().unwrap_or(1) as i32;
        let base = json["base_amplitude"].as_f64().unwrap_or(1.0);
        let legacy = json["normalize"].as_str() == Some("legacy");
        let normalize = json["normalize"].as_bool().unwrap_or(true);
        let weights: Vec<f64> =
            json["amplitude_modifiers"].as_array().into_iter().flatten().filter_map(Value::as_f64).collect();
        let weight = |i: i32| if weights.is_empty() { 1.0 } else { weights[i as usize] };

        let mut frequency = 2f64.powi(first);
        let mut amplitude = base;
        if normalize {
            amplitude *= 2f64.powi(count - 1) / (2f64.powi(count) - 1.0);
        }
        let mut octaves = Vec::new();
        for i in 0..count {
            if weight(i) != 0.0 {
                octaves.push((first + i, frequency, amplitude * weight(i)));
            }
            frequency *= 2.0;
            amplitude *= 0.5;
        }

        // All noises should swing equally far, no matter how many octaves they have.
        const DEVIATION: f64 = 0.270_224_783_124_521_1;
        const THIRD: f64 = 0.333_333_333_333_333_3;
        let factor = if legacy {
            let used: Vec<i32> = (0..count).filter(|i| weight(*i) != 0.0).collect();
            let span = used.last().zip(used.first()).map_or(0, |(last, first)| last - first);
            base * 0.5 * THIRD / (0.1 * (1.0 + 1.0 / f64::from(span + 1)))
        } else {
            let target: f64 = octaves.iter().map(|o| o.2.abs()).sum();
            let variance: f64 = octaves.iter().map(|o| (DEVIATION * o.2.abs()).powi(2)).sum();
            let deviation = variance.sqrt();
            if deviation == 0.0 { 0.0 } else { target * THIRD / (deviation * 2f64.sqrt()) }
        };

        let (one, two) = (random.positional(), random.positional());
        let mut layers = Vec::with_capacity(octaves.len() * 2);
        for (index, frequency, amplitude) in octaves {
            let name = format!("octave_{index}");
            let amplitude = (factor * amplitude) as f32;
            for (source, stretch) in [(one, 1.0), (two, 1.018_126_888_217_522_7)] {
                let noise = Perlin::new(&mut source.named(&name));
                layers.push(Layer { noise, frequency: frequency * stretch, amplitude });
            }
        }
        Ok(Self(layers))
    }

    /// Like [`Self::parse`], but seeded the way the Nether has chosen its biomes ever since.
    pub fn old(json: &Value, random: &mut Random) -> Result<Self, String> {
        /// Values that an unused octave would have drawn
        const SKIPPED: usize = 262;
        let first = json["base_octave"].as_i64().ok_or("Noise without base_octave")? as i32;
        let count = json["octave_count"].as_i64().unwrap_or(1) as i32;
        let mut plain = Self::parse(json, &mut random.clone())?.0;
        let weights: Vec<f64> =
            json["amplitude_modifiers"].as_array().into_iter().flatten().filter_map(Value::as_f64).collect();
        let used = |i: i32| i < count && weights.get(i as usize).is_none_or(|w| *w != 0.0);
        let top = -first;
        if top < count - 1 {
            return Err("This noise has octaves that are too fine".to_owned());
        }
        // The finest octave comes first, twice over: once per half.
        let numbers: Vec<i32> = (0..count).filter(|i| used(*i)).collect();
        let mut halves = [Vec::new(), Vec::new()];
        for half in &mut halves {
            let mut found: Vec<Option<Perlin>> = vec![None; count as usize];
            let finest = Perlin::new(random);
            if used(top) {
                found[top as usize] = Some(finest);
            }
            for i in (0..top).rev() {
                if used(i) {
                    found[i as usize] = Some(Perlin::new(random));
                } else {
                    random.skip(SKIPPED);
                }
            }
            half.extend(found.into_iter().flatten());
        }
        let [one, two] = halves;
        for (i, (one, two)) in one.into_iter().zip(two).enumerate() {
            plain[i * 2].noise = one;
            plain[i * 2 + 1].noise = two;
        }
        // The sum is formed half by half.
        let mut layers: Vec<Option<Layer>> = plain.into_iter().map(Some).collect();
        let order = (0..2).flat_map(|half| (0..numbers.len()).map(move |i| i * 2 + half));
        Ok(Self(order.filter_map(|i| layers[i].take()).collect()))
    }

    /// The stepped base noise from which mountains and overhangs arise.
    pub fn terraced(random: &mut Random, count: i32, smear: f64, total: f64) -> Self {
        let mut frequency = 1.0;
        let mut amplitude = total / (2f64.powi(count) - 1.0);
        let layers = (0..count)
            .map(|_| {
                let noise = Perlin::smeared(random, smear * frequency);
                let layer = Layer { noise, frequency, amplitude: amplitude as f32 };
                frequency /= 2.0;
                amplitude *= 2.0;
                layer
            })
            .collect();
        Self(layers)
    }

    pub fn at(&self, x: f64, y: f64, z: f64) -> f32 {
        self.0.iter().fold(0.0, |sum, layer| {
            let f = layer.frequency;
            sum + layer.amplitude * layer.noise.at(x * f, y * f, z * f)
        })
    }

    /// Adds the noise to a grid. `scale` applies horizontally and vertically.
    pub fn add(&self, out: &mut [f32], volume: &Volume, scale: [f64; 2], amplitude: f32) {
        for layer in &self.0 {
            let scale = scale.map(|s| s * layer.frequency);
            layer.noise.add(out, volume, scale, amplitude * layer.amplitude);
        }
    }
}

/// Simplex noise, used in the game for temperature and vegetation.
#[derive(Clone, Debug)]
pub struct Simplex(Lattice);

impl Simplex {
    pub fn new(random: &mut Random) -> Self {
        Self(Lattice::new(random, 0.0))
    }

    pub fn at(&self, x: f64, y: f64) -> f32 {
        let root = 3f64.sqrt();
        let (skew, unskew) = (0.5 * (root - 1.0), (3.0 - root) / 6.0);
        let (x, y) = (x + self.0.offset[0], y + self.0.offset[1]);
        let s = (x + y) * skew;
        let (i, j) = ((x + s).floor() as i32, (y + s).floor() as i32);
        let t = f64::from(i + j) * unskew;
        let (x0, y0) = (x - (f64::from(i) - t), y - (f64::from(j) - t));
        let (di, dj) = if x0 > y0 { (1, 0) } else { (0, 1) };
        let corner = |x: f64, y: f64, i: i32, j: i32| {
            let g = GRADIENTS[(self.0.hash(i + self.0.hash(j)) % 12) as usize];
            let falloff = 0.5 - x * x - y * y;
            if falloff < 0.0 {
                return 0.0;
            }
            let square = falloff * falloff;
            square * square * (f64::from(g[0]) * x + f64::from(g[1]) * y)
        };
        let (ii, jj) = (i & 0xFF, j & 0xFF);
        let near = corner(x0, y0, ii, jj);
        let middle = corner(x0 - f64::from(di) + unskew, y0 - f64::from(dj) + unskew, ii + di, jj + dj);
        let far = corner(x0 - 1.0 + 2.0 * unskew, y0 - 1.0 + 2.0 * unskew, ii + 1, jj + 1);
        (70.0 * (near + middle + far)) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_and_grid_agree() {
        let json = serde_json::json!({"base_octave": -4, "octave_count": 3});
        let noise = Layers::parse(&json, &mut Random::wide(5)).unwrap();
        let volume = Volume::new([5, 49, 5], [-32, -64, 400], [4, 8, 4]);
        let mut grid = vec![0.0; volume.len()];
        noise.add(&mut grid, &volume, [1.0, 0.5], 1.0);
        for (z, x, y) in (0..5).flat_map(|z| (0..5).flat_map(move |x| (0..49).map(move |y| (z, x, y)))) {
            let [bx, by, bz] = [volume.at(0, x), volume.at(1, y), volume.at(2, z)].map(f64::from);
            let point = noise.at(bx, by * 0.5, bz);
            assert!((grid[volume.index(x, y, z)] - point).abs() < 1e-4);
        }
    }

    #[test]
    fn far_coordinates_stay_finite() {
        let noise = Perlin::new(&mut Random::wide(1));
        assert!(noise.at(3.0e9, 0.5, -3.0e9).is_finite());
        assert_eq!(wrap(5.0), 5.0);
        assert!(wrap(1.0e9).abs() <= 16_777_216.0);
    }
}
