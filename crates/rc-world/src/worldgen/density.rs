//! Density functions: the rules from which terrain and climate arise.
//!
//! They are stored as a tree in the game data and are compiled into [`Function`] at startup. They
//! can be evaluated at a point or over a whole grid. Intermediate values shared by several rules
//! are held by a [`Context`]. It helps decide in which of the two ways a value is produced, and
//! thereby also its last digit.

use std::collections::HashMap;
use std::sync::Arc;

use rc_data::raw::Rules;
use serde_json::Value;

use super::noise::{Layers, Simplex, Volume, lerp, lerp3};
use super::random::{Positional, Random};

type Result<T> = std::result::Result<T, String>;

const X: u8 = 1;
const Y: u8 = 2;
const Z: u8 = 4;
const ALL: u8 = X | Y | Z;

#[derive(Clone, Copy, Debug)]
enum Tiling {
    Clamp,
    Repeat,
    Mirror,
}

#[derive(Clone, Copy, Debug)]
enum Unary {
    Abs,
    Square,
    Cube,
    Sqrt,
    Leaky(f32),
    Reciprocal,
    Negate,
    Squeeze,
    Log,
    Sign,
}

#[derive(Clone, Copy, Debug)]
enum Binary {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
}

#[derive(Debug)]
enum Node {
    Const(f32),
    Noise {
        noise: Arc<Layers>,
        scale: [f64; 2],
    },
    Shifted {
        noise: Arc<Layers>,
        scale: [f64; 2],
        shift: Box<[Node; 2]>,
        lift: Option<Box<Node>>,
    },
    /// Shift in z, read with swapped axes
    Swapped(Arc<Layers>),
    Gradient {
        axis: usize,
        tiling: Tiling,
        from: i32,
        to: i32,
        value: f32,
        slope: f32,
    },
    Unary(Unary, Box<Node>),
    Binary(Binary, Box<Node>, Box<Node>),
    /// The second value is constant.
    Fixed(Binary, Box<Node>, f32),
    /// The first value is constant.
    Leading(Binary, f32, Box<Node>),
    Clamp(Box<Node>, f32, f32),
    Lerp(Box<[Node; 3]>),
    Range {
        input: Box<Node>,
        min: f32,
        max: f32,
        inside: Box<Node>,
        outside: Box<Node>,
    },
    Select {
        input: Box<Node>,
        limits: Vec<f32>,
        options: Vec<Node>,
    },
    /// Only computed at the corners of coarse cells, linear in between
    Interpolated {
        input: Box<Node>,
        wide: i32,
        tall: i32,
    },
    Cached(Arc<Cached>),
    /// Holds the given axes fixed.
    Slice([Option<i32>; 3], Box<Node>),
    Spline(Vec<Node>, Spline),
    TopSurface {
        density: Box<Node>,
        upper: Box<Node>,
        lower: i32,
        step: i32,
    },
    /// Addition around structures
    Beard,
    /// Distance to a point as the crow flies
    Distance([i32; 3]),
    /// The islands far away from the middle of the End
    Islands(Box<Simplex>),
}

/// Height of the outer islands of the End, for half chunks.
fn islands(noise: &Simplex, x: i32, z: i32) -> f32 {
    /// Within this many chunks of the middle there are none.
    const EMPTY: i64 = 64;
    let (cx, cz) = (i64::from(x / 2), i64::from(z / 2));
    let (sx, sz) = (x % 2, z % 2);
    let mut height = -100.0f32;
    for (dx, dz) in (-12..=12).flat_map(|dx| (-12..=12).map(move |dz| (dx, dz))) {
        let (tx, tz) = (cx + i64::from(dx), cz + i64::from(dz));
        if tx * tx + tz * tz > EMPTY * EMPTY && noise.at(tx as f64, tz as f64) < -0.9 {
            let size = ((tx as f32).abs() * 3439.0 + (tz as f32).abs() * 147.0) % 13.0 + 9.0;
            let (x, z) = ((sx - dx * 2) as f32, (sz - dz * 2) as f32);
            height = height.max((100.0 - (x * x + z * z).sqrt() * size).clamp(-100.0, 80.0));
        }
    }
    (height - 8.0) / 128.0
}

fn distance(from: [i32; 3], p: [i32; 3]) -> f32 {
    let [x, y, z] = [0, 1, 2].map(|i| (from[i] - p[i]) as f32);
    (x * x + y * y + z * z).sqrt()
}

#[derive(Debug)]
struct Cached {
    id: usize,
    input: Node,
}

/// Spline over a coordinate whose control values can themselves be splines.
#[derive(Debug)]
enum Spline {
    Const(f32),
    Curve { input: usize, points: Vec<(f32, f32, Spline)> },
}

impl Spline {
    fn eval(&self, fetch: &mut dyn FnMut(usize) -> f32) -> f32 {
        let (input, points) = match self {
            Self::Const(value) => return *value,
            Self::Curve { input, points } => (fetch(*input), points),
        };
        let next = points.partition_point(|p| input >= p.0);
        let beyond = |point: &(f32, f32, Self), value: f32| {
            if point.1 == 0.0 { value } else { value + point.1 * (input - point.0) }
        };
        if next == 0 {
            return beyond(&points[0], points[0].2.eval(fetch));
        }
        let left = &points[next - 1];
        let Some(right) = points.get(next) else {
            return beyond(left, left.2.eval(fetch));
        };
        let width = right.0 - left.0;
        let t = (input - left.0) / width;
        let (a, b) = (left.2.eval(fetch), right.2.eval(fetch));
        let rise = left.1 * width - (b - a);
        let fall = -right.1 * width + (b - a);
        lerp(t, a, b) + t * (1.0 - t) * lerp(t, rise, fall)
    }
}

/// Addition to the density with which structures adapt the terrain to themselves.
pub trait Beard: Sync {
    fn at(&self, x: i32, y: i32, z: i32) -> f32;
    fn add(&self, out: &mut [f32], volume: &Volume);
}

/// A compiled rule.
#[derive(Debug)]
pub struct Function(Node);

#[derive(Default)]
struct Cell {
    volume: Option<Volume>,
    buffer: Vec<f32>,
    point: Option<([i32; 3], f32)>,
}

/// Cache of an evaluation, for example for a chunk.
pub struct Context<'a> {
    cells: Vec<Cell>,
    spare: Vec<Vec<f32>>,
    beard: Option<&'a dyn Beard>,
    caching: bool,
}

impl<'a> Context<'a> {
    pub fn new(beard: Option<&'a dyn Beard>) -> Self {
        Self { cells: Vec::new(), spare: Vec::new(), beard, caching: true }
    }

    /// Without memory, every value is computed anew.
    pub fn uncached() -> Self {
        Self { caching: false, ..Self::new(None) }
    }

    /// Forgets all values but keeps the allocated memory.
    pub fn reset<'b>(mut self, beard: Option<&'b dyn Beard>) -> Context<'b> {
        for cell in &mut self.cells {
            cell.volume = None;
            cell.point = None;
            if cell.buffer.capacity() > 0 {
                self.spare.push(std::mem::take(&mut cell.buffer));
            }
        }
        Context { cells: self.cells, spare: self.spare, beard, caching: self.caching }
    }

    /// A buffer with arbitrary content.
    pub fn take(&mut self, len: usize) -> Vec<f32> {
        // The last one that is just large enough. If small ones grew or large ones served small
        // volumes, every buffer would reach the size of the largest in time.
        let fits = |buffer: &Vec<f32>| (len..=len.saturating_mul(2)).contains(&buffer.capacity());
        let mut buffer = match self.spare.iter().rposition(fits) {
            Some(i) => self.spare.swap_remove(i),
            None => Vec::with_capacity(len),
        };
        buffer.resize(len, 0.0);
        buffer
    }

    pub fn give(&mut self, buffer: Vec<f32>) {
        self.spare.push(buffer);
    }

    fn cell(&mut self, id: usize) -> &mut Cell {
        if self.cells.len() <= id {
            self.cells.resize_with(id + 1, Cell::default);
        }
        &mut self.cells[id]
    }
}

impl Function {
    pub fn at(&self, context: &mut Context<'_>, x: i32, y: i32, z: i32) -> f32 {
        self.0.point(context, [x, y, z])
    }

    #[cfg(test)]
    pub fn fill(&self, context: &mut Context<'_>, volume: &Volume, out: &mut [f32]) {
        debug_assert_eq!(out.len(), volume.len());
        self.0.volume(context, volume, out);
    }

    /// Computes a cuboid in a borrowed buffer, which goes back with [`Context::give`].
    pub fn sample(&self, context: &mut Context<'_>, volume: &Volume) -> Vec<f32> {
        let mut out = context.take(volume.len());
        self.0.volume(context, volume, &mut out);
        out
    }
}

impl Unary {
    #[inline(always)]
    fn apply(self, v: f32) -> f32 {
        match self {
            Self::Abs => v.abs(),
            Self::Square => v * v,
            Self::Cube => v * v * v,
            Self::Sqrt => v.sqrt(),
            Self::Leaky(factor) => {
                if v > 0.0 {
                    v
                } else {
                    v * factor
                }
            }
            Self::Reciprocal => 1.0 / v,
            Self::Negate => -v,
            Self::Squeeze => {
                let c = clamp(v, -1.0, 1.0);
                c / 2.0 - c * c * c / 24.0
            }
            Self::Log => f64::from(v).ln() as f32,
            Self::Sign => {
                if v == 0.0 {
                    v
                } else {
                    v.signum()
                }
            }
        }
    }
}

impl Binary {
    #[inline(always)]
    fn apply(self, a: f32, b: f32) -> f32 {
        match self {
            Self::Add => a + b,
            Self::Sub => a - b,
            Self::Mul => a * b,
            Self::Div => a / b,
            Self::Min => {
                if b < a {
                    b
                } else {
                    a
                }
            }
            Self::Max => {
                if b > a {
                    b
                } else {
                    a
                }
            }
        }
    }
}

#[inline(always)]
fn clamp(v: f32, min: f32, max: f32) -> f32 {
    if v < min { min } else { v.min(max) }
}

#[inline(always)]
fn blend(t: f32, a: f32, b: f32) -> f32 {
    if t == 0.0 {
        a
    } else if t == 1.0 {
        b
    } else {
        lerp(t, a, b)
    }
}

/// Applies `f` to every cell. Compiled separately per operation so that it can be vectorized.
#[inline(always)]
fn each(out: &mut [f32], f: impl Fn(f32) -> f32) {
    for v in out {
        *v = f(*v);
    }
}

#[inline(always)]
fn both(out: &mut [f32], other: &[f32], f: impl Fn(f32, f32) -> f32) {
    for (v, w) in out.iter_mut().zip(other) {
        *v = f(*v, *w);
    }
}

fn gradient(tiling: Tiling, from: i32, to: i32, value: f32, slope: f32, at: i32) -> f32 {
    let range = to - from;
    let offset = match tiling {
        Tiling::Clamp => at.clamp(from.min(to), from.max(to)) - from,
        Tiling::Repeat => floor_mod(at - from, range),
        Tiling::Mirror => {
            let tile = floor_div(at - from, range);
            let inner = at - from - tile * range;
            if tile & 1 == 0 { inner } else { range - inner }
        }
    };
    value + offset as f32 * slope
}

const fn floor_div(a: i32, b: i32) -> i32 {
    let q = a / b;
    if a % b != 0 && (a < 0) != (b < 0) { q - 1 } else { q }
}

const fn floor_mod(a: i32, b: i32) -> i32 {
    a - floor_div(a, b) * b
}

impl Node {
    fn point(&self, context: &mut Context<'_>, p: [i32; 3]) -> f32 {
        let [x, y, z] = p.map(f64::from);
        match self {
            Self::Const(value) => *value,
            Self::Noise { noise, scale } => noise.at(x * scale[0], y * scale[1], z * scale[0]),
            Self::Shifted { noise, scale, shift, lift } => {
                let dx = f64::from(shift[0].point(context, p));
                let dy = lift.as_ref().map_or(0.0, |l| f64::from(l.point(context, p)));
                let dz = f64::from(shift[1].point(context, p));
                noise.at(x * scale[0] + dx, y * scale[1] + dy, z * scale[0] + dz)
            }
            Self::Swapped(noise) => noise.at(z * 0.25, x * 0.25, 0.0) * 4.0,
            Self::Gradient { axis, tiling, from, to, value, slope } => {
                gradient(*tiling, *from, *to, *value, *slope, p[*axis])
            }
            Self::Unary(op, input) => op.apply(input.point(context, p)),
            Self::Binary(op, left, right) => {
                let left = left.point(context, p);
                if left == 0.0 && matches!(op, Binary::Mul | Binary::Div) {
                    return 0.0;
                }
                op.apply(left, right.point(context, p))
            }
            Self::Fixed(op, input, value) => op.apply(input.point(context, p), *value),
            Self::Leading(op, value, input) => op.apply(*value, input.point(context, p)),
            Self::Clamp(input, min, max) => clamp(input.point(context, p), *min, *max),
            Self::Lerp(parts) => {
                let t = parts[0].point(context, p);
                if t == 0.0 {
                    return parts[1].point(context, p);
                }
                if t == 1.0 {
                    return parts[2].point(context, p);
                }
                let first = parts[1].point(context, p);
                lerp(t, first, parts[2].point(context, p))
            }
            Self::Range { input, min, max, inside, outside } => {
                let value = input.point(context, p);
                if value >= *min && value < *max { inside } else { outside }.point(context, p)
            }
            Self::Select { input, limits, options } => {
                let value = input.point(context, p);
                options[select(limits, value)].point(context, p)
            }
            Self::Interpolated { input, wide, tall } => {
                let size = [*wide, *tall, *wide];
                let inner = [0, 1, 2].map(|i| floor_mod(p[i], size[i]));
                if inner == [0; 3] {
                    return input.point(context, p);
                }
                let volume = Volume::new([2; 3], [0, 1, 2].map(|i| p[i] - inner[i]), size);
                let mut corner = [0.0; 8];
                input.volume(context, &volume, &mut corner);
                let at = |x, y, z| corner[volume.index(x, y, z)];
                let t = [0, 1, 2].map(|i| inner[i] as f32 / size[i] as f32);
                lerp3(
                    t,
                    [
                        at(0, 0, 0),
                        at(1, 0, 0),
                        at(0, 1, 0),
                        at(1, 1, 0),
                        at(0, 0, 1),
                        at(1, 0, 1),
                        at(0, 1, 1),
                        at(1, 1, 1),
                    ],
                )
            }
            Self::Cached(cached) => {
                if !context.caching {
                    return cached.input.point(context, p);
                }
                let cell = context.cell(cached.id);
                if let Some((at, value)) = cell.point
                    && at == p
                {
                    return value;
                }
                if let Some(index) = cell.volume.and_then(|v| v.index_of(p)) {
                    return cell.buffer[index];
                }
                let value = cached.input.point(context, p);
                context.cell(cached.id).point = Some((p, value));
                value
            }
            Self::Slice(fixed, input) => input.point(context, std::array::from_fn(|i| fixed[i].unwrap_or(p[i]))),
            Self::Spline(inputs, spline) => {
                let mut known = [None; 8];
                spline.eval(&mut |i| *known[i].get_or_insert_with(|| inputs[i].point(context, p)))
            }
            Self::TopSurface { density, upper, lower, step } => {
                let limit = upper.point(context, p);
                top_surface(density, context, p[0], p[2], limit, *lower, *step)
            }
            Self::Beard => context.beard.map_or(0.0, |b| b.at(p[0], p[1], p[2])),
            Self::Distance(from) => distance(*from, p),
            Self::Islands(noise) => islands(noise, p[0] / 8, p[2] / 8),
        }
    }

    fn volume(&self, context: &mut Context<'_>, volume: &Volume, out: &mut [f32]) {
        match self {
            Self::Const(value) => out.fill(*value),
            Self::Noise { noise, scale } => {
                out.fill(0.0);
                noise.add(out, volume, *scale, 1.0);
            }
            Self::Shifted { noise, scale, shift, lift } => {
                shift[0].volume(context, volume, out);
                let mut depth = context.take(volume.len());
                shift[1].volume(context, volume, &mut depth);
                let height = lift.as_ref().map(|lift| {
                    let mut height = context.take(volume.len());
                    lift.volume(context, volume, &mut height);
                    height
                });
                let mut index = 0;
                for z in 0..volume.size[2] {
                    let bz = f64::from(volume.at(2, z)) * scale[0];
                    for x in 0..volume.size[0] {
                        let bx = f64::from(volume.at(0, x)) * scale[0];
                        for y in 0..volume.size[1] {
                            let by = f64::from(volume.at(1, y)) * scale[1];
                            let dy = height.as_ref().map_or(0.0, |h| f64::from(h[index]));
                            out[index] = noise.at(bx + f64::from(out[index]), by + dy, bz + f64::from(depth[index]));
                            index += 1;
                        }
                    }
                }
                context.give(depth);
                if let Some(height) = height {
                    context.give(height);
                }
            }
            Self::Swapped(noise) => {
                let [sx, sy, sz] = volume.size;
                let turned =
                    Volume::new([sz, sx, 1], [volume.min[2], volume.min[0], 0], [volume.step[2], volume.step[0], 1]);
                let mut buffer = context.take(turned.len());
                buffer.fill(0.0);
                noise.add(&mut buffer, &turned, [0.25, 0.25], 4.0);
                for z in 0..sz {
                    for x in 0..sx {
                        let start = volume.index(x, 0, z);
                        out[start..start + sy as usize].fill(buffer[turned.index(z, x, 0)]);
                    }
                }
                context.give(buffer);
            }
            Self::Distance(from) => {
                for z in 0..volume.size[2] {
                    for x in 0..volume.size[0] {
                        for y in 0..volume.size[1] {
                            let p = [volume.at(0, x), volume.at(1, y), volume.at(2, z)];
                            out[volume.index(x, y, z)] = distance(*from, p);
                        }
                    }
                }
            }
            Self::Islands(noise) => {
                for (z, x) in (0..volume.size[2]).flat_map(|z| (0..volume.size[0]).map(move |x| (z, x))) {
                    let start = volume.index(x, 0, z);
                    let height = islands(noise, volume.at(0, x) / 8, volume.at(2, z) / 8);
                    out[start..start + volume.size[1] as usize].fill(height);
                }
            }
            Self::Gradient { axis, tiling, from, to, value, slope } => {
                let at = |i| gradient(*tiling, *from, *to, *value, *slope, volume.at(*axis, i));
                let rows = volume.size[1] as usize;
                match axis {
                    1 => {
                        let (first, rest) = out.split_at_mut(rows);
                        for (y, slot) in first.iter_mut().enumerate() {
                            *slot = at(y as i32);
                        }
                        rest.chunks_exact_mut(rows).for_each(|column| column.copy_from_slice(first));
                    }
                    _ => {
                        for (i, column) in out.chunks_exact_mut(rows).enumerate() {
                            let (x, z) = (i as i32 % volume.size[0], i as i32 / volume.size[0]);
                            column.fill(at(if *axis == 0 { x } else { z }));
                        }
                    }
                }
            }
            Self::Unary(op, input) => {
                input.volume(context, volume, out);
                match *op {
                    Unary::Abs => each(out, |v| Unary::Abs.apply(v)),
                    Unary::Square => each(out, |v| Unary::Square.apply(v)),
                    Unary::Cube => each(out, |v| Unary::Cube.apply(v)),
                    Unary::Squeeze => each(out, |v| Unary::Squeeze.apply(v)),
                    Unary::Leaky(factor) => each(out, |v| Unary::Leaky(factor).apply(v)),
                    op => each(out, |v| op.apply(v)),
                }
            }
            Self::Binary(op, left, right) => {
                left.volume(context, volume, out);
                let mut other = context.take(volume.len());
                right.volume(context, volume, &mut other);
                match op {
                    Binary::Add => both(out, &other, |a, b| Binary::Add.apply(a, b)),
                    Binary::Sub => both(out, &other, |a, b| Binary::Sub.apply(a, b)),
                    Binary::Mul => both(out, &other, |a, b| Binary::Mul.apply(a, b)),
                    Binary::Div => both(out, &other, |a, b| Binary::Div.apply(a, b)),
                    Binary::Min => both(out, &other, |a, b| Binary::Min.apply(a, b)),
                    Binary::Max => both(out, &other, |a, b| Binary::Max.apply(a, b)),
                }
                context.give(other);
            }
            Self::Fixed(op, input, value) => {
                input.volume(context, volume, out);
                match op {
                    Binary::Add => each(out, |v| v + value),
                    Binary::Mul => each(out, |v| v * value),
                    Binary::Min => each(out, |v| Binary::Min.apply(v, *value)),
                    Binary::Max => each(out, |v| Binary::Max.apply(v, *value)),
                    Binary::Sub | Binary::Div => each(out, |v| op.apply(v, *value)),
                }
            }
            Self::Leading(op, value, input) => {
                input.volume(context, volume, out);
                each(out, |v| op.apply(*value, v));
            }
            Self::Clamp(input, min, max) => {
                input.volume(context, volume, out);
                each(out, |v| clamp(v, *min, *max));
            }
            Self::Lerp(parts) => {
                parts[0].volume(context, volume, out);
                let mut first = context.take(volume.len());
                parts[1].volume(context, volume, &mut first);
                let mut second = context.take(volume.len());
                parts[2].volume(context, volume, &mut second);
                for ((t, a), b) in out.iter_mut().zip(&first).zip(&second) {
                    *t = blend(*t, *a, *b);
                }
                context.give(first);
                context.give(second);
            }
            Self::Range { input, min, max, inside, outside } => {
                inside.volume(context, volume, out);
                let mut choice = context.take(volume.len());
                input.volume(context, volume, &mut choice);
                let mut other = context.take(volume.len());
                outside.volume(context, volume, &mut other);
                for ((v, choice), other) in out.iter_mut().zip(&choice).zip(&other) {
                    if !(*choice >= *min && *choice < *max) {
                        *v = *other;
                    }
                }
                context.give(choice);
                context.give(other);
            }
            Self::Select { input, limits, options } => {
                input.volume(context, volume, out);
                let mut buffers = Vec::with_capacity(options.len());
                for option in options {
                    let mut buffer = context.take(volume.len());
                    option.volume(context, volume, &mut buffer);
                    buffers.push(buffer);
                }
                for (i, v) in out.iter_mut().enumerate() {
                    *v = buffers[select(limits, *v)][i];
                }
                buffers.into_iter().for_each(|b| context.give(b));
            }
            Self::Interpolated { input, wide, tall } => interpolate(input, *wide, *tall, context, volume, out),
            Self::Cached(cached) => {
                if !context.caching {
                    return cached.input.volume(context, volume, out);
                }
                let cell = context.cell(cached.id);
                if cell.volume != Some(*volume) {
                    let old = std::mem::take(&mut cell.buffer);
                    if old.capacity() > 0 {
                        context.give(old);
                    }
                    let mut buffer = context.take(volume.len());
                    cached.input.volume(context, volume, &mut buffer);
                    let cell = context.cell(cached.id);
                    cell.buffer = buffer;
                    cell.volume = Some(*volume);
                }
                out.copy_from_slice(&context.cells[cached.id].buffer);
            }
            Self::Slice(fixed, input) => {
                let mut inner = *volume;
                for axis in 0..3 {
                    if let Some(at) = fixed[axis] {
                        (inner.size[axis], inner.min[axis], inner.step[axis]) = (1, at, 1);
                    }
                }
                if inner.size == volume.size {
                    return input.volume(context, &inner, out);
                }
                let mut buffer = context.take(inner.len());
                input.volume(context, &inner, &mut buffer);
                let mut index = 0;
                let pick = |axis: usize, i: i32| if fixed[axis].is_some() { 0 } else { i };
                for z in 0..volume.size[2] {
                    for x in 0..volume.size[0] {
                        let start = inner.index(pick(0, x), 0, pick(2, z));
                        let column = &mut out[index..index + volume.size[1] as usize];
                        match fixed[1] {
                            Some(_) => column.fill(buffer[start]),
                            None => column.copy_from_slice(&buffer[start..start + column.len()]),
                        }
                        index += column.len();
                    }
                }
                context.give(buffer);
            }
            Self::Spline(inputs, spline) => {
                let mut known: [Option<Vec<f32>>; 8] = Default::default();
                for (index, slot) in out.iter_mut().enumerate() {
                    *slot = spline.eval(&mut |i| {
                        let buffer = known[i].get_or_insert_with(|| {
                            let mut buffer = context.take(volume.len());
                            inputs[i].volume(context, volume, &mut buffer);
                            buffer
                        });
                        buffer[index]
                    });
                }
                known.into_iter().flatten().for_each(|b| context.give(b));
            }
            Self::TopSurface { density, upper, lower, step } => {
                debug_assert_eq!(volume.size[1], 1);
                upper.volume(context, volume, out);
                for z in 0..volume.size[2] {
                    for x in 0..volume.size[0] {
                        let slot = &mut out[volume.index(x, 0, z)];
                        *slot = top_surface(density, context, volume.at(0, x), volume.at(2, z), *slot, *lower, *step);
                    }
                }
            }
            Self::Beard => {
                out.fill(0.0);
                if let Some(beard) = context.beard {
                    beard.add(out, volume);
                }
            }
        }
    }
}

fn select(limits: &[f32], value: f32) -> usize {
    limits.iter().position(|limit| value < *limit).unwrap_or(limits.len())
}

/// Topmost solid place of a column, searched in steps from above.
fn top_surface(density: &Node, context: &mut Context<'_>, x: i32, z: i32, limit: f32, lower: i32, step: i32) -> f32 {
    let mut y = (limit / step as f32).floor() as i32 * step;
    if y > lower {
        while y >= lower {
            if density.point(context, [x, y, z]) > 0.0 {
                return y as f32;
            }
            y -= step;
        }
    }
    lower as f32
}

fn interpolate(input: &Node, wide: i32, tall: i32, context: &mut Context<'_>, volume: &Volume, out: &mut [f32]) {
    let cell = [wide, tall, wide];
    let on_grid =
        |i: usize| (volume.step[i] == cell[i] || volume.size[i] == 1) && floor_mod(volume.min[i], cell[i]) == 0;
    if (0..3).all(on_grid) {
        return input.volume(context, volume, out);
    }
    if volume.step != [1; 3] {
        // First compute every block, then pick out the requested ones.
        let blocks = Volume::blocks([0, 1, 2].map(|i| volume.size[i] * volume.step[i]), volume.min);
        let mut buffer = context.take(blocks.len());
        interpolate(input, wide, tall, context, &blocks, &mut buffer);
        let mut index = 0;
        for z in 0..volume.size[2] {
            for x in 0..volume.size[0] {
                for y in 0..volume.size[1] {
                    out[index] = buffer[blocks.index(x * volume.step[0], y * volume.step[1], z * volume.step[2])];
                    index += 1;
                }
            }
        }
        return context.give(buffer);
    }

    let first = [0, 1, 2].map(|i| floor_div(volume.min[i], cell[i]));
    let count = [0, 1, 2].map(|i| floor_div(volume.last(i), cell[i]) - first[i] + 1);
    let corners = Volume::new(
        [0, 1, 2].map(|i| if floor_mod(volume.last(i), cell[i]) == 0 { count[i] } else { count[i] + 1 }),
        [0, 1, 2].map(|i| first[i] * cell[i]),
        cell,
    );
    let mut values = context.take(corners.len());
    input.volume(context, &corners, &mut values);

    let (step_xz, step_y) = (1.0 / wide as f32, 1.0 / tall as f32);
    for iz in 0..count[2] {
        let next_z = (iz + 1).min(corners.size[2] - 1);
        let base_z = corners.at(2, iz) - volume.min[2];
        let z_range = (-base_z).max(0)..wide.min(volume.size[2] - base_z);
        for ix in 0..count[0] {
            let next_x = (ix + 1).min(corners.size[0] - 1);
            let base_x = corners.at(0, ix) - volume.min[0];
            let x_range = (-base_x).max(0)..wide.min(volume.size[0] - base_x);
            // The four vertical edges of the cell column
            let edge = |x, z| &values[corners.index(x, 0, z)..][..corners.size[1] as usize];
            let edges = [edge(ix, iz), edge(next_x, iz), edge(ix, next_z), edge(next_x, next_z)];
            for iy in 0..count[1] {
                let next_y = (iy + 1).min(corners.size[1] - 1) as usize;
                let base_y = corners.at(1, iy) - volume.min[1];
                let low_y = (-base_y).max(0);
                let high_y = tall.min(volume.size[1] - base_y);
                let low = edges.map(|e| e[iy as usize]);
                let high = edges.map(|e| e[next_y]);
                for z in z_range.clone() {
                    let tz = z as f32 * step_xz;
                    let left = [lerp(tz, low[0], low[2]), lerp(tz, high[0], high[2])];
                    let right = [lerp(tz, low[1], low[3]), lerp(tz, high[1], high[3])];
                    for x in x_range.clone() {
                        let tx = x as f32 * step_xz;
                        let bottom = lerp(tx, left[0], right[0]);
                        let top = lerp(tx, left[1], right[1]);
                        let step = (top - bottom) * step_y;
                        let mut value = bottom + step * low_y as f32;
                        let start = volume.index(base_x + x, base_y + low_y, base_z + z);
                        for slot in &mut out[start..start + (high_y - low_y) as usize] {
                            *slot = value;
                            value += step;
                        }
                    }
                }
            }
        }
    }
    context.give(values);
}

/// Compiles rules from the game data. All functions of one compiler share their intermediate
/// values.
pub struct Compiler<'a> {
    functions: &'a std::collections::BTreeMap<String, Value>,
    noises: &'a std::collections::BTreeMap<String, Value>,
    seeds: Positional,
    /// World seed if the dimension still uses the old random source
    old: Option<i64>,
    built: HashMap<String, Arc<Layers>>,
    caches: HashMap<String, (Arc<Cached>, u8)>,
    axes: HashMap<String, u8>,
    pub rules: &'a Rules,
}

impl<'a> Compiler<'a> {
    pub fn new(rules: &'a Rules, seeds: Positional, old: Option<i64>) -> Result<Self> {
        let section = |kind: &str| rules.get(kind).ok_or_else(|| format!("worldgen/{kind} is missing"));
        Ok(Self {
            rules,
            functions: section("density_function")?,
            noises: section("noise")?,
            seeds,
            old,
            built: HashMap::new(),
            caches: HashMap::new(),
            axes: HashMap::new(),
        })
    }

    pub fn compile(&mut self, json: &Value) -> Result<Function> {
        self.build(json, ALL).map(Function)
    }

    /// A named noise, also outside of density functions.
    pub fn noise(&mut self, name: &Value) -> Result<Arc<Layers>> {
        let name = name.as_str().ok_or("Name of a noise expected")?;
        if let Some(noise) = self.built.get(name) {
            return Ok(noise.clone());
        }
        let json = self.noises.get(rc_data::short(name)).ok_or_else(|| format!("Unknown noise {name}"))?;
        let noise = Arc::new(match (self.old, rc_data::short(name)) {
            (Some(seed), "nether/temperature") => Layers::old(json, &mut Random::linear(seed))?,
            (Some(seed), "nether/vegetation") => Layers::old(json, &mut Random::linear(seed.wrapping_add(1)))?,
            _ => Layers::parse(json, &mut self.seeds.named(name))?,
        });
        self.built.insert(name.to_owned(), noise.clone());
        Ok(noise)
    }

    fn resolve(&self, name: &str) -> Result<&'a Value> {
        self.functions.get(rc_data::short(name)).ok_or_else(|| format!("Unknown density function {name}"))
    }

    /// Which axes does the value depend on?
    fn domain(&mut self, json: &Value) -> Result<u8> {
        if json.is_number() {
            return Ok(0);
        }
        if let Some(name) = json.as_str() {
            if let Some(axes) = self.axes.get(name) {
                return Ok(*axes);
            }
            let axes = self.domain(self.resolve(name)?)?;
            self.axes.insert(name.to_owned(), axes);
            return Ok(axes);
        }
        let mut any = |keys: &[&str]| -> Result<u8> {
            keys.iter().try_fold(0, |axes, key| match json.get(key) {
                Some(part) => Ok(axes | self.domain(part)?),
                None => Ok(axes),
            })
        };
        Ok(match kind(json)? {
            "noise" => {
                let mut axes = ALL;
                if number(json, "y_scale")? == 0.0 {
                    axes &= !Y;
                }
                if number(json, "xz_scale")? == 0.0 {
                    axes &= !(X | Z);
                }
                axes | any(&["shift_x", "shift_y", "shift_z"])?
            }
            "shift_a" | "shift_b" | "blend_alpha" | "blend_offset" | "end_outer_islands" => X | Z,
            "shift" | "old_blended_noise" | "beardifier" | "distance_to_point" => ALL,
            "gradient" => 1 << axis(json)?,
            "slice" => any(&["input"])? & !(1 << axis(json)?),
            "find_top_surface" => any(&["density", "upper_bound"])? & !Y,
            "interval_select" => {
                let mut axes = any(&["input"])?;
                for part in json["functions"].as_array().into_iter().flatten() {
                    axes |= self.domain(part)?;
                }
                axes
            }
            "spline" => {
                let mut inputs = Vec::new();
                collect_coordinates(&json["spline"], &mut inputs);
                inputs.into_iter().try_fold(0, |axes, part| Ok::<_, String>(axes | self.domain(part)?))?
            }
            _ => any(&["left", "right", "input", "alpha", "first", "second", "when_in_range", "when_out_of_range"])?,
        })
    }

    /// Compiles a part. `parent` are the axes of the surrounding expression: if the part depends on
    /// fewer, it is computed only once per remaining axis.
    fn build(&mut self, json: &Value, parent: u8) -> Result<Node> {
        if let Some(name) = json.as_str() {
            return self.build(self.resolve(name)?, parent);
        }
        if let Some(value) = json.as_f64() {
            return Ok(Node::Const(value as f32));
        }
        let kind = kind(json)?;
        if kind == "gradient" {
            return gradient_node(json);
        }
        let domain = self.domain(json)?;
        let node = match kind {
            "cache" => {
                let key = json["input"].to_string();
                let cached = match self.caches.get(&key) {
                    Some((cached, _)) => cached.clone(),
                    None => {
                        // The number is assigned before the content, which may itself have caches.
                        let input = self.build(&json["input"], ALL)?;
                        let cached = Arc::new(Cached { id: self.caches.len(), input });
                        self.caches.insert(key, (cached.clone(), domain));
                        cached
                    }
                };
                Node::Cached(cached)
            }
            _ => self.operator(kind, json, domain)?,
        };
        let missing = parent & !domain;
        if missing == 0 {
            return Ok(node);
        }
        let fixed = [X, Y, Z].map(|axis| (missing & axis != 0).then_some(0));
        Ok(match node {
            Node::Slice(inner, input) => Node::Slice(std::array::from_fn(|i| inner[i].or(fixed[i])), input),
            node => Node::Slice(fixed, Box::new(node)),
        })
    }

    fn operator(&mut self, kind: &str, json: &Value, domain: u8) -> Result<Node> {
        let mut part = |key: &str| -> Result<Box<Node>> {
            let part = json.get(key).ok_or_else(|| format!("{kind} without {key}"))?;
            self.build(part, domain).map(Box::new)
        };
        let unary = |op, input| Node::Unary(op, input);
        Ok(match kind {
            "add" | "sub" | "mul" | "div" | "min" | "max" => binary(kind, *part("left")?, *part("right")?),
            "abs" => unary(Unary::Abs, part("input")?),
            "square" => unary(Unary::Square, part("input")?),
            "cube" => unary(Unary::Cube, part("input")?),
            "sqrt" => unary(Unary::Sqrt, part("input")?),
            "half_negative" => unary(Unary::Leaky(0.5), part("input")?),
            "quarter_negative" => unary(Unary::Leaky(0.25), part("input")?),
            "reciprocal" => unary(Unary::Reciprocal, part("input")?),
            "negate" => unary(Unary::Negate, part("input")?),
            "squeeze" => unary(Unary::Squeeze, part("input")?),
            "log" => unary(Unary::Log, part("input")?),
            "sign" => unary(Unary::Sign, part("input")?),
            "clamp" => Node::Clamp(part("input")?, float(json, "min")?, float(json, "max")?),
            "lerp" => Node::Lerp(Box::new([*part("alpha")?, *part("first")?, *part("second")?])),
            "range_choice" => Node::Range {
                input: part("input")?,
                min: float(json, "min_inclusive")?,
                max: float(json, "max_exclusive")?,
                inside: part("when_in_range")?,
                outside: part("when_out_of_range")?,
            },
            "interval_select" => {
                let input = part("input")?;
                let list = |key: &str| json[key].as_array().ok_or_else(|| format!("{kind} without {key}"));
                Node::Select {
                    input,
                    limits: list("thresholds")?.iter().filter_map(Value::as_f64).map(|v| v as f32).collect(),
                    options: list("functions")?.iter().map(|f| self.build(f, domain)).collect::<Result<_>>()?,
                }
            }
            "interpolated" => Node::Interpolated {
                input: part("input")?,
                wide: number(json, "cell_size_xz")? as i32,
                tall: number(json, "cell_size_y")? as i32,
            },
            // Blends the edges of old worlds, which do not exist here.
            "blend_density" => *part("input")?,
            "blend_alpha" => Node::Const(1.0),
            "blend_offset" => Node::Const(0.0),
            "beardifier" => Node::Beard,
            "slice" => {
                let mut fixed = [None; 3];
                fixed[axis(json)?] = Some(number(json, "coordinate")? as i32);
                Node::Slice(fixed, part("input")?)
            }
            "find_top_surface" => Node::Slice(
                [None, Some(0), None],
                Box::new(Node::TopSurface {
                    density: part("density")?,
                    upper: part("upper_bound")?,
                    lower: number(json, "lower_bound")? as i32,
                    step: number(json, "cell_height")? as i32,
                }),
            ),
            "noise" => {
                let noise = self.noise(&json["noise"])?;
                let scale = [number(json, "xz_scale")?, number(json, "y_scale")?];
                let mut shift = |key: &str| match json.get(key) {
                    Some(part) if part.as_f64() != Some(0.0) => self.build(part, domain).map(Some),
                    _ => Ok(None),
                };
                match (shift("shift_x")?, shift("shift_y")?, shift("shift_z")?) {
                    (None, None, None) => Node::Noise { noise, scale },
                    (x, y, z) => {
                        let or_zero = |n: Option<Node>| n.unwrap_or(Node::Const(0.0));
                        let shift = Box::new([or_zero(x), or_zero(z)]);
                        Node::Shifted { noise, scale, shift, lift: y.map(Box::new) }
                    }
                }
            }
            "shift" | "shift_a" => {
                let scale = [0.25, if kind == "shift" { 0.25 } else { 0.0 }];
                let noise = self.noise(&json["noise"])?;
                Node::Fixed(Binary::Mul, Box::new(Node::Noise { noise, scale }), 4.0)
            }
            "shift_b" => Node::Swapped(self.noise(&json["noise"])?),
            "old_blended_noise" => self.blended(json)?,
            "distance_to_point" => {
                if json["metric"] != "euclidean" {
                    return Err(format!("Unknown metric {}", json["metric"]));
                }
                let at = |i: usize| json["point"][i].as_i64().map(|v| v as i32).ok_or("Point expected");
                Node::Distance([at(0)?, at(1)?, at(2)?])
            }
            "end_outer_islands" => {
                let mut random = Random::linear(self.old.ok_or("The islands need the old random source")?);
                random.skip(17_292);
                Node::Islands(Box::new(Simplex::new(&mut random)))
            }
            "spline" => {
                let mut keys = Vec::new();
                let mut inputs = Vec::new();
                let spline = self.spline(&json["spline"], domain, &mut keys, &mut inputs)?;
                if inputs.len() > 8 {
                    return Err("Spline with too many coordinates".to_owned());
                }
                Node::Spline(inputs, spline)
            }
            other => return Err(format!("Unknown density function {other}")),
        })
    }

    fn blended(&self, json: &Value) -> Result<Node> {
        const BASE: f64 = 684.412;
        const LIMIT: f64 = 0.999_984_74f32 as f64;
        let wide = BASE * number(json, "xz_scale")?;
        let tall = BASE * number(json, "y_scale")?;
        let smear = tall * number(json, "smear_scale_multiplier")?;
        let (factor_xz, factor_y) = (number(json, "xz_factor")?, number(json, "y_factor")?);
        let mut random = self.old.map_or_else(|| self.seeds.named("minecraft:terrain"), Random::linear);
        let mut layers = |count, smear, total| Arc::new(Layers::terraced(&mut random, count, smear, total));
        let low = Node::Noise { noise: layers(16, smear, LIMIT), scale: [wide, tall] };
        let high = Node::Noise { noise: layers(16, smear, LIMIT), scale: [wide, tall] };
        let choice =
            Node::Noise { noise: layers(8, smear / factor_y, 12.75), scale: [wide / factor_xz, tall / factor_y] };
        let choice = Node::Clamp(Box::new(Node::Fixed(Binary::Add, Box::new(choice), 0.5)), 0.0, 1.0);
        Ok(Node::Lerp(Box::new([choice, low, high])))
    }

    fn spline(&mut self, json: &Value, domain: u8, keys: &mut Vec<String>, inputs: &mut Vec<Node>) -> Result<Spline> {
        if let Some(value) = json.as_f64() {
            return Ok(Spline::Const(value as f32));
        }
        let key = json["coordinate"].to_string();
        let input = match keys.iter().position(|k| *k == key) {
            Some(index) => index,
            None => {
                let node = self.build(&json["coordinate"], domain)?;
                keys.push(key);
                inputs.push(node);
                inputs.len() - 1
            }
        };
        let mut points = Vec::new();
        for point in json["points"].as_array().ok_or("Spline without points")? {
            let value = self.spline(&point["value"], domain, keys, inputs)?;
            points.push((float(point, "location")?, float(point, "derivative")?, value));
        }
        Ok(Spline::Curve { input, points })
    }
}

fn binary(kind: &str, left: Node, right: Node) -> Node {
    let op = match kind {
        "add" => Binary::Add,
        "sub" => Binary::Sub,
        "mul" => Binary::Mul,
        "div" => Binary::Div,
        "min" => Binary::Min,
        _ => Binary::Max,
    };
    match (op, left, right) {
        (Binary::Sub | Binary::Div, Node::Const(value), right) => Node::Leading(op, value, Box::new(right)),
        (_, Node::Const(value), right) => Node::Fixed(op, Box::new(right), value),
        (Binary::Sub, left, Node::Const(value)) => Node::Fixed(Binary::Add, Box::new(left), -value),
        (Binary::Div, left, Node::Const(value)) => Node::Fixed(Binary::Mul, Box::new(left), 1.0 / value),
        (_, left, Node::Const(value)) => Node::Fixed(op, Box::new(left), value),
        (_, left, right) => Node::Binary(op, Box::new(left), Box::new(right)),
    }
}

fn gradient_node(json: &Value) -> Result<Node> {
    let (from, to) = (number(json, "from_coordinate")? as i32, number(json, "to_coordinate")? as i32);
    let (value, end) = (float(json, "from_value")?, float(json, "to_value")?);
    let tiling = match json["tiling"].as_str() {
        None | Some("clamp_to_edge") => Tiling::Clamp,
        Some("repeat") => Tiling::Repeat,
        Some("mirrored_repeat") => Tiling::Mirror,
        Some(other) => return Err(format!("Unknown extrapolation {other}")),
    };
    Ok(Node::Gradient { axis: axis(json)?, tiling, from, to, value, slope: (end - value) / (to - from) as f32 })
}

fn collect_coordinates<'v>(json: &'v Value, out: &mut Vec<&'v Value>) {
    if let Some(points) = json["points"].as_array() {
        out.push(&json["coordinate"]);
        points.iter().for_each(|p| collect_coordinates(&p["value"], out));
    }
}

fn kind(json: &Value) -> Result<&str> {
    json["type"].as_str().map(rc_data::short).ok_or_else(|| format!("Rule without a type: {json}"))
}

fn number(json: &Value, key: &str) -> Result<f64> {
    json[key].as_f64().ok_or_else(|| format!("Number {key} is missing in {json}"))
}

fn float(json: &Value, key: &str) -> Result<f32> {
    number(json, key).map(|v| v as f32)
}

fn axis(json: &Value) -> Result<usize> {
    match json["axis"].as_str() {
        Some("x") => Ok(0),
        Some("y") => Ok(1),
        Some("z") => Ok(2),
        _ => Err(format!("Axis is missing in {json}")),
    }
}
