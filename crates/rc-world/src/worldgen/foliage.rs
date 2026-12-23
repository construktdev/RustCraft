//! Baumkronen.

use rc_protocol::BlockPos;
use serde_json::Value;

use super::random::Random;
use super::shape::{EAST, HORIZONTAL, SOUTH, UP, clockwise, opposite};
use super::tree::Site;
use super::trunk::Tip;
use super::values::{Ints, field, float, int, kind};

type Result<T> = std::result::Result<T, String>;

pub struct Crown {
    radius: Ints,
    offset: Ints,
    shape: Shape,
}

enum Shape {
    Blob(i32),
    Bush(i32),
    Fancy(i32),
    Jungle(i32),
    Acacia,
    DarkOak,
    MegaPine(Ints),
    Pine(Ints),
    /// Hoehe des blanken Stamms
    Spruce(Ints),
    /// Hoehe und Zahl der Versuche
    Scattered(Ints, i32),
    /// Hoehe, Luecken am unteren Rand und an den Ecken, haengende Blaetter und ihre Verlaengerung
    Cherry(Ints, [f32; 4]),
    /// Hoehe und Luecken an den Seiten
    Poplar(Ints, f32),
}

impl Crown {
    pub fn parse(json: &Value) -> Result<Self> {
        let ints = |key: &str| Ints::parse(field(json, key)?);
        let shape = match kind(json)? {
            "blob_foliage_placer" => Shape::Blob(int(json, "height")?),
            "bush_foliage_placer" => Shape::Bush(int(json, "height")?),
            "fancy_foliage_placer" => Shape::Fancy(int(json, "height")?),
            "jungle_foliage_placer" => Shape::Jungle(int(json, "height")?),
            "acacia_foliage_placer" => Shape::Acacia,
            "dark_oak_foliage_placer" => Shape::DarkOak,
            "mega_pine_foliage_placer" => Shape::MegaPine(ints("crown_height")?),
            "pine_foliage_placer" => Shape::Pine(ints("height")?),
            "spruce_foliage_placer" => Shape::Spruce(ints("trunk_height")?),
            "random_spread_foliage_placer" => {
                Shape::Scattered(ints("foliage_height")?, int(json, "leaf_placement_attempts")?)
            }
            "cherry_foliage_placer" => {
                let chances = [
                    float(json, "wide_bottom_layer_hole_chance")?,
                    float(json, "corner_hole_chance")?,
                    float(json, "hanging_leaves_chance")?,
                    float(json, "hanging_leaves_extension_chance")?,
                ];
                Shape::Cherry(ints("height")?, chances)
            }
            "poplar_foliage_placer" => Shape::Poplar(ints("height")?, float(json, "side_hole_chance")?),
            other => return Err(format!("Unbekannte Krone {other}")),
        };
        Ok(Self { radius: ints("radius")?, offset: ints("offset")?, shape })
    }

    pub fn height(&self, random: &mut Random, tree: i32) -> i32 {
        match &self.shape {
            Shape::Blob(height) | Shape::Bush(height) | Shape::Fancy(height) | Shape::Jungle(height) => *height,
            Shape::Acacia => 0,
            Shape::DarkOak => 4,
            Shape::Spruce(trunk) => (tree - trunk.get(random)).max(4),
            Shape::MegaPine(height)
            | Shape::Pine(height)
            | Shape::Scattered(height, _)
            | Shape::Cherry(height, _)
            | Shape::Poplar(height, _) => height.get(random),
        }
    }

    pub fn radius(&self, random: &mut Random, trunk: i32) -> i32 {
        let radius = self.radius.get(random);
        if let Shape::Pine(_) = self.shape { radius + random.below((trunk + 1).max(1)) } else { radius }
    }

    pub fn grow(&self, site: &mut Site<'_, '_>, tip: &Tip, height: i32, radius: i32) {
        let offset = self.offset.get(site.random);
        let Tip { p, double, .. } = *tip;
        let wide = radius + tip.wider;
        let raised = p.offset(0, offset, 0);
        match &self.shape {
            Shape::Blob(_) => {
                for y in (offset - height..=offset).rev() {
                    let r = (wide - 1 - y / 2).max(0);
                    row(site, p, r, y, double, |random, [dx, dz]| {
                        dx == r && dz == r && (random.below(2) == 0 || y == 0)
                    });
                }
            }
            Shape::Bush(_) => {
                for y in (offset - height..=offset).rev() {
                    let r = wide - 1 - y;
                    row(site, p, r, y, double, |random, [dx, dz]| dx == r && dz == r && random.below(2) == 0);
                }
            }
            Shape::Fancy(_) => {
                for y in (offset - height..=offset).rev() {
                    let r = radius + i32::from(y != offset && y != offset - height);
                    row(site, p, r, y, double, |_, [dx, dz]| {
                        (dx as f32 + 0.5).powi(2) + (dz as f32 + 0.5).powi(2) > (r * r) as f32
                    });
                }
            }
            Shape::Jungle(_) => {
                let height = if double { height } else { 1 + site.random.below(2) };
                for y in (offset - height..=offset).rev() {
                    let r = wide + 1 - y;
                    row(site, p, r, y, double, round(r));
                }
            }
            Shape::Acacia => {
                for (r, y) in [(wide, -1 - height), (radius - 1, -height), (wide - 1, 0)] {
                    row(site, raised, r, y, double, |_, [dx, dz]| match y {
                        0 => (dx > 1 || dz > 1) && dx != 0 && dz != 0,
                        _ => dx == r && dz == r && r > 0,
                    });
                }
            }
            Shape::DarkOak => dark_oak(site, raised, radius, double),
            Shape::MegaPine(_) => {
                let mut last = 0;
                for y in p.y - height + offset..=p.y + offset {
                    let down = p.y - y;
                    let smooth = wide + (down as f32 / height as f32 * 3.5).floor() as i32;
                    let jagged = down > 0 && smooth == last && y & 1 == 0;
                    last = smooth;
                    let r = smooth + i32::from(jagged);
                    row(site, BlockPos::new(p.x, y, p.z), r, 0, double, round(r));
                }
            }
            Shape::Pine(_) => {
                let mut r = 0;
                for y in (offset - height..=offset).rev() {
                    row(site, p, r, y, double, cornerless(r));
                    if r >= 1 && y == offset - height + 1 {
                        r -= 1;
                    } else if r < wide {
                        r += 1;
                    }
                }
            }
            Shape::Spruce(_) => {
                let mut r = site.random.below(2);
                let [mut min, mut max] = [0, 1];
                for y in (-height..=offset).rev() {
                    row(site, p, r, y, double, cornerless(r));
                    if r >= max {
                        r = min;
                        min = 1;
                        max = (max + 1).min(wide);
                    } else {
                        r += 1;
                    }
                }
            }
            Shape::Scattered(_, attempts) => {
                for _ in 0..*attempts {
                    let mut spread = |by: i32| site.random.below(by) - site.random.below(by);
                    let [dx, dy, dz] = [spread(radius), spread(height), spread(radius)];
                    site.leaf(p.offset(dx, dy, dz));
                }
            }
            Shape::Cherry(_, chances) => cherry(site, raised, wide - 1, height, double, *chances),
            Shape::Poplar(_, holes) => poplar(site, raised, wide - 1, height, *holes),
        }
    }
}

fn round(r: i32) -> impl Fn(&mut Random, [i32; 2]) -> bool {
    move |_, [dx, dz]| dx + dz >= 7 || dx * dx + dz * dz > r * r
}

fn cornerless(r: i32) -> impl Fn(&mut Random, [i32; 2]) -> bool {
    move |_, [dx, dz]| dx == r && dz == r && r > 0
}

/// Alle Felder einer Schicht. Dicke Staemme verbreitern sie nach Osten und Sueden um eins.
fn layer(r: i32, double: bool) -> impl Iterator<Item = (i32, i32)> {
    let end = r + i32::from(double);
    (-r..=end).flat_map(move |dx| (-r..=end).map(move |dz| (dx, dz)))
}

/// Abstand vom Stamm, bei dicken Staemmen von der naeheren Haelfte.
fn from_trunk(d: i32, double: bool) -> i32 {
    if double { d.abs().min((d - 1).abs()) } else { d.abs() }
}

/// Setzt eine Schicht Blaetter und laesst aus, was `skips` verlangt.
fn row(
    site: &mut Site<'_, '_>,
    p: BlockPos,
    r: i32,
    y: i32,
    double: bool,
    skips: impl Fn(&mut Random, [i32; 2]) -> bool,
) {
    for (dx, dz) in layer(r, double) {
        if !skips(site.random, [from_trunk(dx, double), from_trunk(dz, double)]) {
            site.leaf(p.offset(dx, y, dz));
        }
    }
}

fn dark_oak(site: &mut Site<'_, '_>, p: BlockPos, radius: i32, double: bool) {
    if !double {
        let r = radius + 2;
        row(site, p, r, -1, double, move |_, [dx, dz]| dx == r && dz == r);
        row(site, p, radius + 1, 0, double, |_, _| false);
        return;
    }
    row(site, p, radius + 2, -1, double, |_, _| false);
    let r = radius + 3;
    for (dx, dz) in layer(r, double) {
        if !((dx == -r || dx >= r) && (dz == -r || dz >= r)) {
            site.leaf(p.offset(dx, 0, dz));
        }
    }
    let r = radius + 2;
    row(site, p, r, 1, double, move |_, [dx, dz]| dx + dz > r * 2 - 2);
    if site.random.coin() {
        row(site, p, radius, 2, double, |_, _| false);
    }
}

fn cherry(site: &mut Site<'_, '_>, p: BlockPos, r: i32, height: i32, double: bool, chances: [f32; 4]) {
    let [edge_holes, corner_holes, hanging, extension] = chances;
    let mut cover = |site: &mut Site<'_, '_>, r: i32, y: i32| {
        row(site, p, r, y, double, |random, [dx, dz]| {
            if y == -1 && (dx == r || dz == r) && random.f32() < edge_holes {
                return true;
            }
            let corner = dx == r && dz == r;
            if r > 2 {
                corner || dx + dz > r * 2 - 2 && random.f32() < corner_holes
            } else {
                corner && random.f32() < corner_holes
            }
        });
    };
    cover(site, r - 2, height - 3);
    cover(site, r - 1, height - 4);
    for y in (0..=height - 5).rev() {
        cover(site, r, y);
    }
    let trunk = p.offset(0, -1, 0);
    let mut hang = |site: &mut Site<'_, '_>, at: BlockPos, chance: f32| {
        let distance = (at.x - trunk.x).abs() + (at.y - trunk.y).abs() + (at.z - trunk.z).abs();
        distance < 7 && site.random.f32() <= chance && site.leaf(at)
    };
    for (r, y) in [(r, -1), (r - 1, -2)] {
        cover(site, r, y);
        let thick = i32::from(double);
        for along in HORIZONTAL {
            let out = clockwise(along);
            let reach = r + if out == EAST || out == SOUTH { thick } else { 0 };
            let start = p.offset(0, y - 1, 0).steps(out, reach).steps(opposite(along), r);
            for i in 0..2 * r + thick {
                let at = start.steps(along, i);
                if site.leaves.contains(at.step(UP)) && hang(site, at, hanging) {
                    hang(site, at.offset(0, -1, 0), extension);
                }
            }
        }
    }
}

/// Schmale Krone mit rautenfoermigem Querschnitt.
fn poplar(site: &mut Site<'_, '_>, p: BlockPos, r: i32, height: i32, holes: f32) {
    let flipped = site.random.coin();
    let tapers = |y: i32| y == height - 1 || y == height - 2;
    // So viele Bloecke fehlen an der Ecke, in der ein Feld liegt.
    let cut = |r: i32, y: i32, dx: i32, dz: i32| {
        if dx * dz != 0 && (dx.signum() == dz.signum()) == flipped { r - 1 } else { r + i32::from(tapers(y)) }
    };
    let cover = |site: &mut Site<'_, '_>, r: i32, y: i32| {
        for (dx, dz) in layer(r, false) {
            if tapers(y) && (dx.abs() == r || dz.abs() == r) {
                continue;
            }
            let hole = i32::from(site.random.f32() <= holes);
            if dx.abs() + dz.abs() <= r * 2 - (cut(r, y, dx, dz) + hole) {
                site.leaf(p.offset(dx, y, dz));
            }
        }
    };
    cover(site, r - 2, height - 1);
    cover(site, r - 1, height - 2);
    cover(site, r - 1, height - 3);
    for y in (1..=height - 4).rev() {
        cover(site, r, y);
    }
    let y = height - 4;
    for (dx, dz) in layer(r, false) {
        let inner = dx.abs() + dz.abs() <= r * 2 - (cut(r, y, dx, dz) + 2);
        if inner && (dz == 0 && r - dx.abs() >= 4 || dx == 0 && r - dz.abs() >= 4) {
            site.branch_in_crown(p.offset(dx, y, dz), if dz == 0 { "x" } else { "z" });
        }
    }
    cover(site, r - 1, 0);
    cover(site, (r - 2).clamp(1, 2), -1);
}
