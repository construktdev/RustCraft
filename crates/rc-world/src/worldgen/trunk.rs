//! Staemme: gerade, gegabelte, dicke und solche mit Aesten.

use std::f32::consts::TAU;
use std::f64::consts::PI;

use rc_data::BlockSet;
use rc_protocol::BlockPos;
use serde_json::Value;

use super::carver::{cos, sin};
use super::feature::Library;
use super::predicate::block_set;
use super::random::Random;
use super::shape::{ALL, AXES, DOWN, EAST, HORIZONTAL, SOUTH, UP, axis, opposite};
use super::tree::Site;
use super::values::{Ints, field, float, int, int_or, kind};

type Result<T> = std::result::Result<T, String>;

/// Ansatzpunkt einer Krone.
pub struct Tip {
    pub p: BlockPos,
    /// So viel breiter als ueblich wird die Krone.
    pub wider: i32,
    /// Sitzt auf einem Stamm von 2x2 Bloecken.
    pub double: bool,
}

impl Tip {
    const fn new(p: BlockPos) -> Self {
        Self { p, wider: 0, double: false }
    }
}

pub struct Trunk {
    /// Mindesthoehe und zwei zufaellige Zuschlaege
    height: [i32; 3],
    /// Bloecke, durch die der Stamm ausser Luft und Pflanzen noch waechst
    pub through: BlockSet,
    shape: Shape,
}

enum Shape {
    Straight,
    Forking,
    Giant,
    Jungle,
    DarkOak,
    Fancy,
    Bending { bare: i32, length: Ints },
    Branching { steps: Ints, chance: f32, length: Ints },
    Cherry { branches: Ints, length: Ints, start: [i32; 2], end: Ints },
    Poplar { above: Ints, branches: Ints },
}

impl Trunk {
    pub fn parse(library: &Library<'_>, json: &Value) -> Result<Self> {
        let ints = |key: &str| Ints::parse(field(json, key)?);
        let mut through = BlockSet::default();
        let shape = match kind(json)? {
            "straight_trunk_placer" => Shape::Straight,
            "forking_trunk_placer" => Shape::Forking,
            "giant_trunk_placer" => Shape::Giant,
            "mega_jungle_trunk_placer" => Shape::Jungle,
            "dark_oak_trunk_placer" => Shape::DarkOak,
            "fancy_trunk_placer" => Shape::Fancy,
            "bending_trunk_placer" => {
                Shape::Bending { bare: int_or(json, "min_height_for_leaves", 1), length: ints("bend_length")? }
            }
            "upwards_branching_trunk_placer" => {
                through = block_set(library.data, field(json, "can_grow_through")?)?;
                Shape::Branching {
                    steps: ints("extra_branch_steps")?,
                    chance: float(json, "place_branch_per_log_probability")?,
                    length: ints("extra_branch_length")?,
                }
            }
            "cherry_trunk_placer" => {
                let start = field(json, "branch_start_offset_from_top")?;
                Shape::Cherry {
                    branches: ints("branch_count")?,
                    length: ints("branch_horizontal_length")?,
                    start: [int(start, "min_inclusive")?, int(start, "max_inclusive")?],
                    end: ints("branch_end_offset_from_top")?,
                }
            }
            "poplar_trunk_placer" => {
                Shape::Poplar { above: ints("trunk_height_above_branches")?, branches: ints("branch_amount")? }
            }
            other => return Err(format!("Unbekannter Stamm {other}")),
        };
        let height = [int(json, "base_height")?, int(json, "height_rand_a")?, int(json, "height_rand_b")?];
        Ok(Self { height, through, shape })
    }

    pub fn height(&self, random: &mut Random) -> i32 {
        let [base, a, b] = self.height;
        base + random.below(a + 1) + random.below(b + 1)
    }

    /// Laesst den Stamm bei `p` wachsen und liefert die Ansatzpunkte der Krone.
    pub fn grow(&self, site: &mut Site<'_, '_>, height: i32, p: BlockPos) -> Vec<Tip> {
        let below = p.step(DOWN);
        match &self.shape {
            Shape::Branching { .. } => {}
            Shape::Giant | Shape::Jungle | Shape::DarkOak => {
                for p in [below, below.step(EAST), below.step(SOUTH), below.step(SOUTH).step(EAST)] {
                    site.ground(p);
                }
            }
            // Der gebogene Stamm waehlt seine Richtung vor dem Boden.
            Shape::Bending { bare, length } => return bending(site, height, p, *bare, length),
            _ => site.ground(below),
        }
        match &self.shape {
            Shape::Straight => {
                for y in 0..height {
                    site.log(p.offset(0, y, 0));
                }
                vec![Tip::new(p.offset(0, height, 0))]
            }
            Shape::Forking => forking(site, height, p),
            Shape::Giant => vec![giant(site, height, p)],
            Shape::Jungle => jungle(site, height, p),
            Shape::DarkOak => dark_oak(site, height, p),
            Shape::Fancy => fancy(site, height, p),
            Shape::Bending { .. } => Vec::new(),
            Shape::Branching { steps, chance, length } => branching(site, height, p, steps, *chance, length),
            Shape::Cherry { branches, length, start, end } => cherry(site, height, p, [branches, length, end], *start),
            Shape::Poplar { above, branches } => {
                let crown = height - above.get(site.random);
                for y in 0..height {
                    let at = p.offset(0, y, 0);
                    site.log(at);
                    let mut faces = ALL;
                    site.random.shuffle(&mut faces);
                    if y == crown - 1 {
                        let count = branches.get(site.random) as usize;
                        for face in faces.into_iter().filter(|face| axis(*face) != 0).take(count) {
                            site.log_along(at.step(face), AXES[axis(face)]);
                        }
                    }
                }
                vec![Tip::new(p.offset(0, crown, 0))]
            }
        }
    }
}

fn bending(site: &mut Site<'_, '_>, height: i32, p: BlockPos, bare: i32, length: &Ints) -> Vec<Tip> {
    let face = *site.random.pick(&HORIZONTAL);
    site.ground(p.step(DOWN));
    let mut tips = Vec::new();
    let mut at = p;
    for i in 0..height {
        if i + 1 >= height - 1 + site.random.below(2) {
            at = at.step(face);
        }
        site.log(at);
        if i >= bare {
            tips.push(Tip::new(at));
        }
        at = at.step(UP);
    }
    for _ in 0..=length.get(site.random) {
        site.log(at);
        tips.push(Tip::new(at));
        at = at.step(face);
    }
    tips
}

fn forking(site: &mut Site<'_, '_>, height: i32, p: BlockPos) -> Vec<Tip> {
    let lean = *site.random.pick(&HORIZONTAL);
    let bend = height - site.random.below(4) - 1;
    let mut steps = 3 - site.random.below(3);
    let mut tips = Vec::new();
    let mut top = None;
    let mut at = p;
    for y in 0..height {
        if y >= bend && steps > 0 {
            at = at.step(lean);
            steps -= 1;
        }
        let log = BlockPos::new(at.x, p.y + y, at.z);
        if site.log(log) {
            top = Some(log.y + 1);
        }
    }
    if let Some(y) = top {
        tips.push(Tip { p: BlockPos::new(at.x, y, at.z), wider: 1, double: false });
    }

    let branch = *site.random.pick(&HORIZONTAL);
    if branch != lean {
        let mut y = bend - site.random.below(2) - 1;
        let mut steps = 1 + site.random.below(3);
        (at, top) = (p, None);
        while y < height && steps > 0 {
            if y >= 1 {
                at = at.step(branch);
                let log = BlockPos::new(at.x, p.y + y, at.z);
                if site.log(log) {
                    top = Some(log.y + 1);
                }
            }
            y += 1;
            steps -= 1;
        }
        if let Some(y) = top {
            tips.push(Tip::new(BlockPos::new(at.x, y, at.z)));
        }
    }
    tips
}

fn giant(site: &mut Site<'_, '_>, height: i32, p: BlockPos) -> Tip {
    for y in 0..height {
        let columns: &[[i32; 2]] = if y < height - 1 { &[[0, 0], [1, 0], [1, 1], [0, 1]] } else { &[[0, 0]] };
        for [dx, dz] in columns {
            // Vorhandenes Holz bleibt stehen, gesetzt wird nur, wo Platz ist.
            site.log(p.offset(*dx, y, *dz));
        }
    }
    Tip { p: p.offset(0, height, 0), wider: 0, double: true }
}

fn jungle(site: &mut Site<'_, '_>, height: i32, p: BlockPos) -> Vec<Tip> {
    let mut tips = vec![giant(site, height, p)];
    let mut y = height - 2 - site.random.below(4);
    while y > height / 2 {
        let angle = f64::from(site.random.f32() * TAU);
        let mut end = p;
        for i in 0..5 {
            let along = |part: f32| (1.5 + part * i as f32) as i32;
            end = p.offset(along(cos(angle)), y, along(sin(angle)));
            site.log(end.offset(0, i / 2 - 3, 0));
        }
        tips.push(Tip { p: end, wider: -2, double: false });
        y -= 2 + site.random.below(4);
    }
    tips
}

fn dark_oak(site: &mut Site<'_, '_>, height: i32, p: BlockPos) -> Vec<Tip> {
    let lean = *site.random.pick(&HORIZONTAL);
    let bend = height - site.random.below(4);
    let mut steps = 2 - site.random.below(3);
    let mut at = p;
    for y in 0..height {
        if y >= bend && steps > 0 {
            at = at.step(lean);
            steps -= 1;
        }
        let log = BlockPos::new(at.x, p.y + y, at.z);
        if site.is_air_or_leaves(log) {
            for log in [log, log.step(EAST), log.step(SOUTH), log.step(EAST).step(SOUTH)] {
                site.log(log);
            }
        }
    }
    let top = p.y + height - 1;
    let mut tips = vec![Tip { p: BlockPos::new(at.x, top, at.z), wider: 0, double: true }];
    for (dx, dz) in (-1..=2).flat_map(|dx| (-1..=2).map(move |dz| (dx, dz))) {
        if (0..=1).contains(&dx) && (0..=1).contains(&dz) || site.random.below(3) > 0 {
            continue;
        }
        let end = BlockPos::new(p.x + dx, top, p.z + dz);
        for i in 0..site.random.below(3) + 2 {
            site.log(end.offset(0, -i - 1, 0));
        }
        tips.push(Tip::new(end));
    }
    tips
}

/// Eiche mit Aesten, deren Laenge dem Umriss einer Kugel folgt.
fn fancy(site: &mut Site<'_, '_>, height: i32, p: BlockPos) -> Vec<Tip> {
    let height = height + 2;
    let trunk = (f64::from(height) * 0.618).floor() as i32;
    let top = p.y + trunk;
    // Ende jedes Astes und die Hoehe, in der er am Stamm ansetzt
    let mut branches = vec![(p.offset(0, height - 5, 0), top)];
    for y in (0..=height - 5).rev() {
        let Some(reach) = outline(height, y) else { continue };
        let radius = f64::from(reach) * (f64::from(site.random.f32()) + 0.328);
        let angle = f64::from(site.random.f32() * 2.0) * PI;
        let x = (radius * angle.sin() + 0.5).floor() as i32;
        let z = (radius * angle.cos() + 0.5).floor() as i32;
        let end = p.offset(x, y - 1, z);
        if !limb_fits(site, end, end.offset(0, 5, 0)) {
            continue;
        }
        let slope = f64::from(end.y) - f64::from(x * x + z * z).sqrt() * 0.381;
        let base = if slope > f64::from(top) { top } else { slope as i32 };
        if limb_fits(site, BlockPos::new(p.x, base, p.z), end) {
            branches.push((end, base));
        }
    }
    limb(site, p, p.offset(0, trunk, 0));
    let kept = |base: i32| f64::from(base - p.y) >= f64::from(height) * 0.2;
    branches.retain(|(_, base)| kept(*base));
    for (end, base) in &branches {
        let start = BlockPos::new(p.x, *base, p.z);
        if start != *end {
            limb(site, start, *end);
        }
    }
    branches.into_iter().map(|(end, _)| Tip::new(end)).collect()
}

/// Halbe Breite der Krone in der Hoehe `y`.
fn outline(height: i32, y: i32) -> Option<f32> {
    if (y as f32) < height as f32 * 0.3 {
        return None;
    }
    let radius = height as f32 / 2.0;
    let from_middle = radius - y as f32;
    Some(if from_middle == 0.0 {
        radius * 0.5
    } else if from_middle.abs() >= radius {
        0.0
    } else {
        (radius * radius - from_middle * from_middle).sqrt() * 0.5
    })
}

/// Bloecke auf der Strecke zwischen zwei Punkten.
fn line(from: BlockPos, to: BlockPos) -> impl Iterator<Item = BlockPos> {
    let by = [to.x - from.x, to.y - from.y, to.z - from.z];
    let steps = by.iter().map(|d| d.abs()).max().unwrap_or(0);
    let per_step = by.map(|d| if steps == 0 { 0.0 } else { d as f32 / steps as f32 });
    (0..=steps).map(move |i| {
        let [x, y, z] = per_step.map(|d| (0.5 + i as f32 * d).floor() as i32);
        from.offset(x, y, z)
    })
}

fn limb_fits(site: &Site<'_, '_>, from: BlockPos, to: BlockPos) -> bool {
    from == to || line(from, to).all(|p| site.is_free(p))
}

fn limb(site: &mut Site<'_, '_>, from: BlockPos, to: BlockPos) {
    for p in line(from, to) {
        let (dx, dz) = ((p.x - from.x).abs(), (p.z - from.z).abs());
        site.log_along(
            p,
            if dx == 0 && dz == 0 {
                "y"
            } else if dx >= dz {
                "x"
            } else {
                "z"
            },
        );
    }
}

fn branching(site: &mut Site<'_, '_>, height: i32, p: BlockPos, steps: &Ints, chance: f32, length: &Ints) -> Vec<Tip> {
    let mut tips = Vec::new();
    for y in 0..height {
        let trunk = p.offset(0, y, 0);
        if site.log(trunk) && y < height - 1 && site.random.f32() < chance {
            let face = *site.random.pick(&HORIZONTAL);
            let reach = length.get(site.random);
            let start = (reach - length.get(site.random) - 1).max(0);
            let steps = steps.get(site.random);
            let (mut at, mut top) = (trunk, trunk.y + start);
            for i in (start..height).take(steps.max(0) as usize).filter(|i| *i >= 1) {
                at = at.step(face);
                let log = BlockPos::new(at.x, trunk.y + i, at.z);
                top = log.y + i32::from(site.log(log));
                tips.push(Tip::new(log));
            }
            if top - trunk.y > 1 {
                let end = BlockPos::new(at.x, top, at.z);
                tips.extend([Tip::new(end), Tip::new(end.offset(0, -2, 0))]);
            }
        }
        if y == height - 1 {
            tips.push(Tip::new(trunk.step(UP)));
        }
    }
    tips
}

fn cherry(
    site: &mut Site<'_, '_>,
    height: i32,
    p: BlockPos,
    [branches, length, end]: [&Ints; 3],
    [min, max]: [i32; 2],
) -> Vec<Tip> {
    let first = (height - 1 + site.random.between(min, max)).max(0);
    let mut second = (height - 1 + site.random.between(min, max - 1)).max(0);
    if second >= first {
        second += 1;
    }
    let count = branches.get(site.random);
    let trunk = match count {
        3 => height,
        2.. => first.max(second) + 1,
        _ => first + 1,
    };
    for y in 0..trunk {
        site.log(p.offset(0, y, 0));
    }
    let mut tips = Vec::new();
    if count == 3 {
        tips.push(Tip::new(p.offset(0, trunk, 0)));
    }
    let face = *site.random.pick(&HORIZONTAL);
    let sides = [(face, first), (opposite(face), second)];
    for (face, start) in sides.into_iter().take(if count >= 2 { 2 } else { 1 }) {
        let along = AXES[axis(face)];
        let end_y = height - 1 + end.get(site.random);
        // Der Ast holt weiter aus, wenn der Stamm neben ihm weiterwaechst.
        let wide = start < trunk - 1 || end_y < start;
        let end = p.steps(face, length.get(site.random) + i32::from(wide)).offset(0, end_y, 0);
        let mut at = p.offset(0, start, 0);
        for _ in 0..if wide { 2 } else { 1 } {
            at = at.step(face);
            site.log_along(at, along);
        }
        let vertical = if end.y > at.y { UP } else { DOWN };
        loop {
            let rise = (end.y - at.y).abs();
            let distance = rise + (end.x - at.x).abs() + (end.z - at.z).abs();
            if distance == 0 {
                break;
            }
            if site.random.f32() < rise as f32 / distance as f32 {
                at = at.step(vertical);
                site.log(at);
            } else {
                at = at.step(face);
                site.log_along(at, along);
            }
        }
        tips.push(Tip::new(end.step(UP)));
    }
    tips
}
