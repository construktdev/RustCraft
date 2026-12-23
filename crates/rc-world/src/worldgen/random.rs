//! Random sources of world generation.
//!
//! The same seed should result in the same world as in the game, so the source, number and order of
//! draws have to match exactly. There are three kinds: Xoroshiro128++ with the full 64 bits per
//! draw, the same source tapped bit by bit (this is how features roll) and the old linear
//! congruential generator used by caves and structures.

use md5::{Digest, Md5};

const GOLDEN: u64 = 0x9E37_79B9_7F4A_7C15;
const SILVER: u64 = 0x6A09_E667_F3BC_C909;
const LINEAR_FACTOR: u64 = 0x5_DEEC_E66D;
const LINEAR_MASK: u64 = (1 << 48) - 1;

const F32_UNIT: f32 = 1.0 / (1u32 << 24) as f32;
const F64_UNIT: f64 = 1.0 / (1u64 << 53) as f64;

const fn mix(mut z: u64) -> u64 {
    z = (z ^ z >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ z >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ z >> 31
}

#[derive(Clone, Copy, Debug)]
struct Xoro {
    lo: u64,
    hi: u64,
}

impl Xoro {
    const fn new(lo: u64, hi: u64) -> Self {
        if lo | hi == 0 { Self { lo: GOLDEN, hi: SILVER } } else { Self { lo, hi } }
    }

    const fn seeded(seed: i64) -> Self {
        let lo = seed as u64 ^ SILVER;
        Self::new(mix(lo), mix(lo.wrapping_add(GOLDEN)))
    }

    #[inline]
    const fn next(&mut self) -> u64 {
        let (lo, mut hi) = (self.lo, self.hi);
        let out = lo.wrapping_add(hi).rotate_left(17).wrapping_add(lo);
        hi ^= lo;
        self.lo = lo.rotate_left(49) ^ hi ^ hi << 21;
        self.hi = hi.rotate_left(28);
        out
    }
}

#[derive(Clone, Copy, Debug)]
enum Source {
    Long(Xoro),
    Bits(Xoro),
    Linear(u64),
}

#[derive(Clone, Debug)]
pub struct Random {
    source: Source,
    /// The normal distribution yields values in pairs, the second one waits here.
    spare: Option<f64>,
}

impl Random {
    const fn from(source: Source) -> Self {
        Self { source, spare: None }
    }

    /// The full 64 bits per draw, for everything that depends on the world seed.
    pub const fn wide(seed: i64) -> Self {
        Self::from(Source::Long(Xoro::seeded(seed)))
    }

    /// Tapped bit by bit, for features.
    pub const fn narrow(seed: i64) -> Self {
        Self::from(Source::Bits(Xoro::seeded(seed)))
    }

    pub const fn linear(seed: i64) -> Self {
        Self::from(Source::Linear(scramble(seed)))
    }

    /// Resets the seed. A waiting value of the normal distribution is kept.
    pub const fn reseed(&mut self, seed: i64) {
        self.source = match self.source {
            Source::Long(_) => Source::Long(Xoro::seeded(seed)),
            Source::Bits(_) => Source::Bits(Xoro::seeded(seed)),
            Source::Linear(_) => Source::Linear(scramble(seed)),
        };
    }

    #[inline]
    fn bits(&mut self, count: u32) -> i32 {
        match &mut self.source {
            Source::Long(x) | Source::Bits(x) => (x.next() >> (64 - count)) as i32,
            Source::Linear(state) => {
                *state = state.wrapping_mul(LINEAR_FACTOR).wrapping_add(11) & LINEAR_MASK;
                (*state >> (48 - count)) as i32
            }
        }
    }

    #[inline]
    pub fn int(&mut self) -> i32 {
        match &mut self.source {
            Source::Long(x) => x.next() as i32,
            _ => self.bits(32),
        }
    }

    /// Uniform in `0..bound`.
    #[inline]
    pub fn below(&mut self, bound: i32) -> i32 {
        debug_assert!(bound > 0, "empty range");
        if let Source::Long(x) = &mut self.source {
            let bound = bound as u32;
            let mut product = (x.next() & 0xFFFF_FFFF) * u64::from(bound);
            if (product as u32) < bound {
                let limit = bound.wrapping_neg() % bound;
                while (product as u32) < limit {
                    product = (x.next() & 0xFFFF_FFFF) * u64::from(bound);
                }
            }
            return (product >> 32) as i32;
        }
        if bound & (bound - 1) == 0 {
            return ((i64::from(bound) * i64::from(self.bits(31))) >> 31) as i32;
        }
        loop {
            let sample = self.bits(31);
            let value = sample % bound;
            if sample.wrapping_sub(value).wrapping_add(bound - 1) >= 0 {
                return value;
            }
        }
    }

    /// Uniform from `min` up to and including `max`.
    #[inline]
    pub fn between(&mut self, min: i32, max: i32) -> i32 {
        self.below(max - min + 1) + min
    }

    /// Like [`Self::between`], but an empty range results in `min` without a draw.
    #[inline]
    pub fn within(&mut self, min: i32, max: i32) -> i32 {
        if min >= max { min } else { self.between(min, max) }
    }

    #[inline]
    pub fn long(&mut self) -> i64 {
        match &mut self.source {
            Source::Long(x) => x.next() as i64,
            _ => (i64::from(self.bits(32)) << 32).wrapping_add(i64::from(self.bits(32))),
        }
    }

    #[inline]
    pub fn coin(&mut self) -> bool {
        match &mut self.source {
            Source::Long(x) => x.next() & 1 != 0,
            _ => self.bits(1) != 0,
        }
    }

    #[inline]
    pub fn f32(&mut self) -> f32 {
        self.bits(24) as f32 * F32_UNIT
    }

    #[inline]
    pub fn f64(&mut self) -> f64 {
        match &mut self.source {
            Source::Long(x) => (x.next() >> 11) as f64 * F64_UNIT,
            _ => {
                let high = i64::from(self.bits(26)) << 27;
                (high + i64::from(self.bits(27))) as f64 * F64_UNIT
            }
        }
    }

    pub fn gaussian(&mut self) -> f64 {
        if let Some(value) = self.spare.take() {
            return value;
        }
        loop {
            let x = 2.0 * self.f64() - 1.0;
            let y = 2.0 * self.f64() - 1.0;
            let square = x * x + y * y;
            if square < 1.0 && square != 0.0 {
                let scale = (-2.0 * square.ln() / square).sqrt();
                self.spare = Some(y * scale);
                return x * scale;
            }
        }
    }

    /// Triangular distribution around `mean`.
    pub fn triangle(&mut self, mean: f64, spread: f64) -> f64 {
        mean + spread * (self.f64() - self.f64())
    }

    pub fn skip(&mut self, count: usize) {
        for _ in 0..count {
            match &mut self.source {
                Source::Long(x) => {
                    x.next();
                }
                _ => {
                    self.bits(32);
                }
            }
        }
    }

    /// Splits off an independent source.
    pub fn fork(&mut self) -> Self {
        Self::from(match self.source {
            Source::Long(_) | Source::Bits(_) => {
                let (lo, hi) = self.pair();
                Source::Long(Xoro::new(lo, hi))
            }
            Source::Linear(_) => Source::Linear(scramble(self.long())),
        })
    }

    /// Splits off a source that yields sources of their own for every position or name.
    pub fn positional(&mut self) -> Positional {
        match self.source {
            Source::Long(_) | Source::Bits(_) => {
                let (lo, hi) = self.pair();
                Positional::Xoro(lo, hi)
            }
            Source::Linear(_) => Positional::Linear(self.long()),
        }
    }

    /// Two full draws of the inner source, even if it is otherwise tapped bit by bit.
    fn pair(&mut self) -> (u64, u64) {
        match &mut self.source {
            Source::Long(x) | Source::Bits(x) => {
                let lo = x.next();
                (lo, x.next())
            }
            Source::Linear(_) => unreachable!(),
        }
    }

    /// Shuffles a list uniformly, from back to front.
    pub fn shuffle<T>(&mut self, list: &mut [T]) {
        for i in (1..list.len()).rev() {
            list.swap(i, self.below(i as i32 + 1) as usize);
        }
    }

    /// One element of the list. It must not be empty.
    pub fn pick<'a, T>(&mut self, list: &'a [T]) -> &'a T {
        &list[self.below(list.len() as i32) as usize]
    }
}

const fn scramble(seed: i64) -> u64 {
    (seed as u64 ^ LINEAR_FACTOR) & LINEAR_MASK
}

/// Hash value of a position, also the seed of position-bound rolls.
pub const fn position_seed(x: i32, y: i32, z: i32) -> i64 {
    let mut l = x.wrapping_mul(3_129_871) as i64 ^ (z as i64).wrapping_mul(116_129_781) ^ y as i64;
    l = l.wrapping_mul(l).wrapping_mul(42_317_861).wrapping_add(l.wrapping_mul(11));
    l >> 16
}

/// Source of separate random sources per position or name.
#[derive(Clone, Copy, Debug)]
pub enum Positional {
    Xoro(u64, u64),
    Linear(i64),
}

impl Positional {
    #[inline]
    pub const fn at(&self, x: i32, y: i32, z: i32) -> Random {
        self.seeded(position_seed(x, y, z))
    }

    pub const fn seeded(&self, seed: i64) -> Random {
        Random::from(match *self {
            Self::Xoro(lo, hi) => Source::Long(Xoro::new(seed as u64 ^ lo, hi)),
            Self::Linear(base) => Source::Linear(scramble(seed ^ base)),
        })
    }

    pub fn named(&self, name: &str) -> Random {
        Random::from(match *self {
            Self::Xoro(lo, hi) => {
                let hash: [u8; 16] = Md5::digest(name.as_bytes()).into();
                let half = |i: usize| u64::from_be_bytes(std::array::from_fn(|n| hash[i + n]));
                Source::Long(Xoro::new(half(0) ^ lo, half(8) ^ hi))
            }
            Self::Linear(base) => Source::Linear(scramble(i64::from(string_hash(name)) ^ base)),
        })
    }
}

/// Hash value of a string as Java computes it.
pub fn string_hash(text: &str) -> i32 {
    text.encode_utf16().fold(0i32, |hash, unit| hash.wrapping_mul(31).wrapping_add(i32::from(unit)))
}

/// Seed of all features of a chunk. `x` and `z` are its smallest block coordinates.
pub fn decoration_seed(seed: i64, x: i32, z: i32) -> i64 {
    chunk_seed(Random::narrow(seed), seed, x, z)
}

/// Seed of the animals that are created with a chunk.
pub fn population_seed(seed: i64, x: i32, z: i32) -> i64 {
    chunk_seed(Random::linear(seed), seed, x, z)
}

fn chunk_seed(mut random: Random, seed: i64, x: i32, z: i32) -> i64 {
    let a = random.long() | 1;
    let b = random.long() | 1;
    i64::from(x).wrapping_mul(a).wrapping_add(i64::from(z).wrapping_mul(b)) ^ seed
}

/// Source for large things such as caves and structures that have their origin in chunk `x`, `z`.
pub fn origin_random(seed: i64, x: i32, z: i32) -> Random {
    let mut random = Random::linear(seed);
    let a = random.long();
    let b = random.long();
    random.reseed(i64::from(x).wrapping_mul(a) ^ i64::from(z).wrapping_mul(b) ^ seed);
    random
}

/// Source for the position of a structure in its grid cell.
pub fn salted_random(seed: i64, x: i32, z: i32, salt: i32) -> Random {
    Random::linear(
        i64::from(x)
            .wrapping_mul(341_873_128_712)
            .wrapping_add(i64::from(z).wrapping_mul(132_897_987_541))
            .wrapping_add(seed)
            .wrapping_add(i64::from(salt)),
    )
}

/// Do slimes spawn below ground in this chunk?
pub fn is_slime_chunk(seed: i64, x: i32, z: i32) -> bool {
    let part = |v: i32, factor: i32| i64::from(v.wrapping_mul(factor));
    let sum = seed
        .wrapping_add(i64::from(x.wrapping_mul(x).wrapping_mul(4_987_142)))
        .wrapping_add(part(x, 5_947_611))
        .wrapping_add(i64::from(z.wrapping_mul(z)).wrapping_mul(4_392_871))
        .wrapping_add(part(z, 389_711));
    Random::linear(sum ^ 987_234_911).below(10) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The linear generator is the one from the Java library, whose values are known.
    #[test]
    fn linear_source_matches_the_java_library() {
        let mut random = Random::linear(42);
        assert_eq!([random.int(), random.int()], [-1_170_105_035, 234_785_527]);
        let mut random = Random::linear(42);
        assert_eq!([random.below(10), random.below(10), random.below(10)], [0, 3, 8]);
        assert_eq!(string_hash("hello"), 99_162_322);
    }

    #[test]
    fn positional_sources_do_not_depend_on_order() {
        let base = Random::wide(7).positional();
        let first = base.at(1, 2, 3).long();
        base.named("something").long();
        assert_eq!(first, base.at(1, 2, 3).long());
        assert_ne!(first, base.at(3, 2, 1).long());
    }
}
