//! Merkmale der kalten Gegenden: Schneedecke, Blaueis, Eisberge und Eisnadeln.

use rc_protocol::BlockPos;
use serde_json::Value;

use super::feature::{Feature, Library};
use super::predicate::Test;
use super::proto::MOTION;
use super::random::Random;
use super::region::Region;
use super::shape::{ALL, DOWN, EAST, NORTH, SOUTH, UP, WEST};
use super::values::field;
use super::{MIN_Y, SEA_LEVEL, block_state};

type Result<T> = std::result::Result<T, String>;

/// Vereist Gewaesser und legt Schnee auf alles, was offen liegt.
pub struct Freeze;

impl Freeze {
    pub const fn parse(_: &mut Library<'_>, _: &Value) -> Result<Self> {
        Ok(Self)
    }
}

impl Feature for Freeze {
    fn place(&self, region: &mut Region<'_>, _: &mut Random, p: BlockPos) -> bool {
        let blocks = region.tables.blocks;
        for (dx, dz) in (0..256).map(|i| (i >> 4, i & 15)) {
            let top = BlockPos::new(p.x + dx, region.height(MOTION, p.x + dx, p.z + dz), p.z + dz);
            let below = top.step(DOWN);
            let biome = region.biome(top);
            if region.freezes(biome, below) {
                region.set(below, blocks.ice);
            }
            if region.snows(biome, top) {
                region.set(top, blocks.snow);
                let ground = region.get(below);
                if region.tables.data.block(ground).has("snowy") {
                    region.set(below, region.tables.data.with(ground, "snowy", "true"));
                }
            }
        }
        true
    }
}

pub struct BlueIce;

impl BlueIce {
    pub const fn parse(_: &mut Library<'_>, _: &Value) -> Result<Self> {
        Ok(Self)
    }
}

impl Feature for BlueIce {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let blocks = region.tables.blocks;
        let is = |region: &Region<'_>, p, sample| region.tables.is(region.get(p), sample);
        if p.y > SEA_LEVEL - 1
            || !is(region, p, blocks.water) && !is(region, p.step(DOWN), blocks.water)
            || !ALL[1..].iter().any(|face| is(region, p.step(*face), blocks.packed_ice))
        {
            return false;
        }
        region.set(p, blocks.blue_ice);
        for _ in 0..200 {
            let dy = random.below(5) - random.below(6);
            let spread = if dy < 2 { 3 + dy / 2 } else { 3 };
            if spread < 1 {
                continue;
            }
            let dx = random.below(spread) - random.below(spread);
            let p = p.offset(dx, dy, random.below(spread) - random.below(spread));
            let state = region.get(p);
            let soft = [blocks.water, blocks.packed_ice, blocks.ice].iter().any(|s| region.tables.is(state, *s));
            if (soft || region.tables.data.is_air(state))
                && ALL.iter().any(|face| is(region, p.step(*face), blocks.blue_ice))
            {
                region.set(p, blocks.blue_ice);
            }
        }
        true
    }
}

pub struct Iceberg {
    state: u16,
}

/// Masse eines Eisbergs: rund oder laenglich.
struct Berg {
    center: BlockPos,
    /// Halbachsen und Drehung eines laenglichen Eisbergs
    ellipse: Option<([i32; 2], f64)>,
    snowy: bool,
    width: i32,
}

impl Iceberg {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self { state: block_state(library.data, field(json, "state")?)? })
    }

    /// Setzt einen Block, wenn er im Umriss dieser Schicht liegt.
    fn block(
        &self,
        region: &mut Region<'_>,
        random: &mut Random,
        berg: &Berg,
        height: i32,
        [x, y, z]: [i32; 3],
        [radius, a]: [i32; 2],
    ) {
        let distance = match berg.ellipse {
            Some(([_, c], angle)) => {
                let narrow = if y > 0 && height - y <= 3 { 4 - (height - y) } else { 0 };
                ellipse(x, z, a, c - narrow, angle)
            }
            None => {
                let ragged = 10.0 * random.f32().clamp(0.2, 0.8) / radius as f32;
                f64::from(ragged) + f64::from(x * x) + f64::from(z * z) - f64::from(radius * radius)
            }
        };
        if distance >= 0.0 {
            return;
        }
        let rim = if berg.ellipse.is_some() { -0.5 } else { f64::from(-6 - random.below(3)) };
        if distance > rim && random.f64() > 0.9 {
            return;
        }
        let blocks = region.tables.blocks;
        let p = berg.center.offset(x, y, z);
        let state = region.get(p);
        let water = region.tables.is(state, blocks.water);
        let soft = water || [blocks.snow_block, blocks.ice].iter().any(|s| region.tables.is(state, *s));
        if !soft && !region.tables.data.is_air(state) {
            return;
        }
        let regular = berg.ellipse.is_none() || random.f64() > 0.05;
        let part = if berg.ellipse.is_some() { 3 } else { 2 };
        let snow = berg.snowy
            && !water
            && f64::from(height - y) <= f64::from(random.below((height / part).max(1))) + f64::from(height) * 0.6
            && regular;
        region.set(p, if snow { blocks.snow_block } else { self.state });
    }

    /// Entfernt schwebende und duenne Stellen ueber Wasser.
    fn smooth(region: &mut Region<'_>, berg: &Berg, height: i32) {
        let blocks = region.tables.blocks;
        let a = berg.ellipse.map_or(berg.width / 2, |(axes, _)| axes[0]);
        for x in -a..=a {
            for z in -a..=a {
                for y in 0..=height {
                    let p = berg.center.offset(x, y, z);
                    let ice = is_berg(region, p);
                    if !ice && !region.tables.is(region.get(p), blocks.snow) {
                        continue;
                    }
                    if region.is_air(p.step(DOWN)) {
                        region.set(p, blocks.air);
                        region.set(p.step(UP), blocks.air);
                    } else if ice {
                        let open = [WEST, EAST, NORTH, SOUTH].iter().filter(|face| !is_berg(region, p.step(**face)));
                        if open.count() >= 3 {
                            region.set(p, blocks.air);
                        }
                    }
                }
            }
        }
    }

    /// Schneidet eine Bucht hinein.
    fn cut(region: &mut Region<'_>, random: &mut Random, berg: &Berg, axes: [i32; 2], height: i32) {
        let width = berg.width;
        let sx = if random.coin() { -1 } else { 1 };
        let sz = if random.coin() { -1 } else { 1 };
        let mut shift = || {
            let near = random.below((width / 2 - 2).max(1));
            if random.coin() { width / 2 + 1 - random.below((width - width / 2 - 1).max(1)) } else { near }
        };
        let (mut dx, mut dz) = (shift(), shift());
        let angle = if let Some((_, angle)) = berg.ellipse {
            dx = random.below((axes[0] - 5).max(1));
            dz = dx;
            angle + std::f64::consts::FRAC_PI_2
        } else {
            random.f64() * 2.0 * std::f64::consts::PI
        };
        let (dx, dz) = (sx * dx, sz * dz);
        let mut carve = |region: &mut Region<'_>, radius: i32, y: i32| {
            let a = radius + 1 + axes[0] / 3;
            let c = (radius - 3).min(3) + axes[1] / 2 - 1;
            for x in -a..a {
                for z in -a..a {
                    let p = berg.center.offset(x, y, z);
                    if ellipse(x - dx, z - dz, a, c, angle) >= 0.0 || !is_berg(region, p) {
                        continue;
                    }
                    if y < 0 {
                        region.set(p, region.tables.blocks.water);
                        continue;
                    }
                    region.set(p, region.tables.blocks.air);
                    if region.tables.is(region.get(p.step(UP)), region.tables.blocks.snow) {
                        region.set(p.step(UP), region.tables.blocks.air);
                    }
                }
            }
        };
        for y in 0..height - 3 {
            let radius = round_radius(random, y, height, width);
            carve(region, radius, y);
        }
        let mut y = -1;
        while y > -height + random.below(5) {
            let radius = steep_radius(random, -y, height, width);
            carve(region, radius, y);
            y -= 1;
        }
    }
}

fn is_berg(region: &Region<'_>, p: BlockPos) -> bool {
    let (state, blocks) = (region.get(p), &region.tables.blocks);
    [blocks.packed_ice, blocks.snow_block, blocks.blue_ice].iter().any(|s| region.tables.is(state, *s))
}

fn ellipse(x: i32, z: i32, a: i32, c: i32, angle: f64) -> f64 {
    let (x, z) = (f64::from(x), f64::from(z));
    let long = (x * angle.cos() - z * angle.sin()) / f64::from(a);
    let short = (x * angle.sin() + z * angle.cos()) / f64::from(c);
    long * long + short * short - 1.0
}

fn round_radius(random: &mut Random, y: i32, height: i32, width: i32) -> i32 {
    let k = 3.5 - random.f32();
    let (h, w) = (height as f32, width as f32);
    let mut scale = (1.0 - (y * y) as f32 / (h * k)) * w;
    if height > 15 + random.below(5) {
        let y = if y < 3 + random.below(6) { y / 2 } else { y };
        scale = (1.0 - y as f32 / (h * k * 0.4)) * w;
    }
    (scale / 2.0).ceil() as i32
}

fn steep_radius(random: &mut Random, y: i32, height: i32, width: i32) -> i32 {
    let k = 1.0 + random.f32() / 2.0;
    ((1.0 - y as f32 / (height as f32 * k)) * width as f32 / 2.0).ceil() as i32
}

impl Feature for Iceberg {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let snowy = random.f64() > 0.7;
        let angle = random.f64() * 2.0 * std::f64::consts::PI;
        let long = 11 - random.below(5);
        let short = 3 + random.below(3);
        let oval = random.f64() > 0.7;
        let mut over = if oval { random.below(6) + 6 } else { random.below(15) + 3 };
        if !oval && random.f64() > 0.9 {
            over += random.below(19) + 7;
        }
        let under = (over + random.below(11)).min(18);
        let width = (over + random.below(7) - random.below(5)).min(11);
        let a = if oval { long } else { 11 };
        let berg = Berg {
            center: BlockPos::new(p.x, SEA_LEVEL, p.z),
            ellipse: oval.then_some(([long, short], angle)),
            snowy,
            width,
        };
        let columns = || (-a..a).flat_map(move |x| (-a..a).map(move |z| (x, z)));
        for (x, z) in columns() {
            for y in 0..over {
                let radius = match oval {
                    true => ((1.0 - (y * y) as f32 / over as f32) * width as f32 / 2.0).ceil() as i32,
                    false => round_radius(random, y, over, width),
                };
                if oval || x < radius {
                    self.block(region, random, &berg, over, [x, y, z], [radius, a]);
                }
            }
        }
        Self::smooth(region, &berg, over);
        for (x, z) in columns() {
            for y in (1 - under..0).rev() {
                let narrow = match oval {
                    true => (a as f32 * (1.0 - (y * y) as f32 / (under as f32 * 8.0))).ceil() as i32,
                    false => a,
                };
                let radius = steep_radius(random, -y, under, width);
                if x < radius {
                    self.block(region, random, &berg, under, [x, y, z], [radius, narrow]);
                }
            }
        }
        if random.f64() > if oval { 0.1 } else { 0.7 } {
            Self::cut(region, random, &berg, [long, short], over);
        }
        true
    }
}

/// Eisnadeln der Eiszapfentundra.
pub struct Spike {
    state: u16,
    ground: Test,
    replace: Test,
}

impl Spike {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            state: block_state(library.data, field(json, "state")?)?,
            ground: Test::parse(library.data, field(json, "can_place_on")?)?,
            replace: Test::parse(library.data, field(json, "can_replace")?)?,
        })
    }

    fn soft(&self, region: &Region<'_>, p: BlockPos) -> bool {
        region.is_air(p) || self.replace.holds(region, p)
    }
}

impl Feature for Spike {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, mut p: BlockPos) -> bool {
        while region.is_air(p) && p.y > MIN_Y + 2 {
            p = p.step(DOWN);
        }
        if !self.ground.holds(region, p) {
            return false;
        }
        p = p.offset(0, random.below(4), 0);
        let height = random.below(4) + 7;
        let width = height / 4 + random.below(2);
        if width > 1 && random.below(60) == 0 {
            p = p.offset(0, 10 + random.below(30), 0);
        }
        for y in 0..height {
            let scale = (1.0 - y as f32 / height as f32) * width as f32;
            let r = scale.ceil() as i32;
            for x in -r..=r {
                for z in -r..=r {
                    let (dx, dz) = (x.abs() as f32 - 0.25, z.abs() as f32 - 0.25);
                    if (x, z) != (0, 0) && dx * dx + dz * dz > scale * scale {
                        continue;
                    }
                    if (x.abs() == r || z.abs() == r) && random.f32() > 0.75 {
                        continue;
                    }
                    for y in [y, -y].into_iter().take(if y != 0 && r > 1 { 2 } else { 1 }) {
                        let p = p.offset(x, y, z);
                        if self.soft(region, p) {
                            region.set(p, self.state);
                        }
                    }
                }
            }
        }
        let r = (width - 1).clamp(0, 1);
        for (x, z) in (-r..=r).flat_map(|x| (-r..=r).map(move |z| (x, z))) {
            let mut at = p.offset(x, -1, z);
            let mut run = if x != 0 && z != 0 { random.below(5) } else { 50 };
            while at.y > 50 && (self.soft(region, at) || region.get(at) == self.state) {
                region.set(at, self.state);
                at = at.step(DOWN);
                run -= 1;
                if run <= 0 {
                    at = at.offset(0, -(random.below(5) + 1), 0);
                    run = random.below(5);
                }
            }
        }
        true
    }
}
