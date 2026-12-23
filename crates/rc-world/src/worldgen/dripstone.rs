//! Tropfstein und Schwefelspitzen: einzeln, in Gruppen und als Saeulen.

use std::f32::consts::{PI, TAU};
use std::ops::{Add, Div, Mul, Sub};

use rc_data::BlockSet;
use rc_protocol::BlockPos;
use serde_json::Value;

use super::block_state;
use super::carver::{cos, sin};
use super::feature::{Feature, Library};
use super::predicate::block_set;
use super::proto::RAW_SURFACE;
use super::random::Random;
use super::region::Region;
use super::shape::{ALL, DOWN, FACES, HORIZONTAL, UP, opposite};
use super::values::{Floats, Ints, between, field, float, float_or, int, int_or, normal};

type Result<T> = std::result::Result<T, String>;

/// Gestein, auf dem Spitzen wachsen, und die Spitzen selbst.
struct Material {
    base: u16,
    point: u16,
    replaceable: BlockSet,
}

impl Material {
    fn parse(library: &Library<'_>, json: &Value) -> Result<Self> {
        let state = |key: &str| block_state(library.data, field(json, key)?);
        Ok(Self {
            base: state("base_block")?,
            point: state("pointed_block")?,
            replaceable: block_set(library.data, field(json, "replaceable_blocks")?)?,
        })
    }

    fn is_base(&self, region: &Region<'_>, p: BlockPos) -> bool {
        let state = region.get(p);
        region.tables.is(state, self.base) || self.replaceable.contains(region.tables.block(state))
    }

    fn cover(&self, region: &mut Region<'_>, p: BlockPos) -> bool {
        let fits = self.replaceable.contains(region.tables.block(region.get(p)));
        fits && {
            region.set(p, self.base);
            true
        }
    }

    /// Laesst eine Spitze von `p` aus in Richtung `tip` wachsen.
    fn grow(&self, region: &mut Region<'_>, p: BlockPos, tip: usize, length: i32, merged: bool) {
        if !self.is_base(region, p.step(opposite(tip))) {
            return;
        }
        let data = region.tables.data;
        let point = data.with(self.point, "vertical_direction", FACES[tip]);
        for i in 0..length {
            let thickness = match length - i {
                1 if merged => "tip_merge",
                1 => "tip",
                2 => "frustum",
                _ if i == 0 => "base",
                _ => "middle",
            };
            let p = p.steps(tip, i);
            let wet = if region.is_water(p) { "true" } else { "false" };
            region.set(p, data.with(data.with(point, "thickness", thickness), "waterlogged", wet));
        }
    }
}

fn is_open(region: &Region<'_>, p: BlockPos) -> bool {
    region.is_empty_or_water(p) || region.tables.is(region.get(p), region.tables.blocks.lava)
}

pub struct Speleothem {
    material: Material,
    taller: f32,
    spread: [f32; 3],
}

impl Speleothem {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            material: Material::parse(library, json)?,
            taller: float_or(json, "chance_of_taller_generation", 0.2),
            spread: [
                ("chance_of_directional_spread", 0.7),
                ("chance_of_spread_radius2", 0.5),
                ("chance_of_spread_radius3", 0.5),
            ]
            .map(|(key, default)| float_or(json, key, default)),
        })
    }
}

impl Feature for Speleothem {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let tip = match [UP, DOWN].map(|face| self.material.is_base(region, p.step(face))) {
            [true, true] if random.coin() => DOWN,
            [true, false] => DOWN,
            [_, true] => UP,
            [false, false] => return false,
        };
        let root = p.step(opposite(tip));
        self.material.cover(region, root);
        for face in HORIZONTAL {
            let mut at = root;
            for (i, chance) in self.spread.iter().enumerate() {
                if random.f32() > *chance {
                    break;
                }
                at = at.step(if i == 0 { face } else { *random.pick(&ALL) });
                self.material.cover(region, at);
            }
        }
        let tall = random.f32() < self.taller && region.is_empty_or_water(p.step(tip));
        self.material.grow(region, p, tip, if tall { 2 } else { 1 }, false);
        true
    }
}

pub struct Cluster {
    material: Material,
    search: i32,
    height: Ints,
    radius: Ints,
    max_difference: i32,
    deviation: i32,
    thickness: Ints,
    density: Floats,
    wetness: Floats,
    edge_chance: f32,
    edge_reach: i32,
    center_reach: i32,
}

/// Bildet `0..=end` auf den Bereich `to` ab, ohne ihn zu verlassen.
fn ramp<T>(value: T, end: T, to: [T; 2]) -> T
where
    T: Copy + PartialOrd + From<u8> + Add<Output = T> + Sub<Output = T> + Mul<Output = T> + Div<Output = T>,
{
    let part = value / end;
    if part < T::from(0) {
        to[0]
    } else if part > T::from(1) {
        to[1]
    } else {
        to[0] + part * (to[1] - to[0])
    }
}

impl Cluster {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let ints = |key: &str| Ints::parse(field(json, key)?);
        let floats = |key: &str| Floats::parse(field(json, key)?);
        Ok(Self {
            material: Material::parse(library, json)?,
            search: int(json, "floor_to_ceiling_search_range")?,
            height: ints("height")?,
            radius: ints("radius")?,
            max_difference: int(json, "max_stalagmite_stalactite_height_diff")?,
            deviation: int(json, "height_deviation")?,
            thickness: ints("speleothem_block_layer_thickness")?,
            density: floats("density")?,
            wetness: floats("wetness")?,
            edge_chance: float(json, "chance_of_speleothem_at_max_distance_from_center")?,
            edge_reach: int(json, "max_distance_from_edge_affecting_chance_of_speleothem")?,
            center_reach: int(json, "max_distance_from_center_affecting_height_bias")?,
        })
    }

    fn length(&self, random: &mut Random, dx: i32, dz: i32, density: f32, max: i32) -> i32 {
        if random.f32() > density {
            return 0;
        }
        let distance = f64::from(dx.abs() + dz.abs());
        let mean = ramp(distance, f64::from(self.center_reach), [f64::from(max) / 2.0, 0.0]);
        normal(random, mean as f32, self.deviation as f32).max(0.0).min(max as f32) as i32
    }

    /// Kann an dieser Stelle des Bodens eine Pfuetze liegen?
    fn holds_pool(&self, region: &Region<'_>, p: BlockPos) -> bool {
        let state = region.get(p);
        let taken = [region.tables.blocks.water, self.material.base, self.material.point];
        if taken.iter().any(|s| region.tables.is(state, *s)) || region.is_water(p.step(UP)) {
            return false;
        }
        let rock = &region.tables.base_stone;
        let tight = |face: usize| {
            let near = p.step(face);
            rock.contains(region.tables.block(region.get(near))) || region.is_water(near)
        };
        HORIZONTAL.into_iter().chain([DOWN]).all(tight)
    }

    fn cover(&self, region: &mut Region<'_>, mut p: BlockPos, layers: i32, face: usize) {
        for _ in 0..layers {
            if !self.material.cover(region, p) {
                return;
            }
            p = p.step(face);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn column(
        &self,
        region: &mut Region<'_>,
        random: &mut Random,
        p: BlockPos,
        [dx, dz]: [i32; 2],
        wetness: f32,
        chance: f64,
        height: i32,
        density: f32,
    ) {
        let blocks = region.tables.blocks;
        let open = |state| region.tables.data.is_air(state) || region.tables.is(state, blocks.water);
        let Some(span) = region.scan(p, self.search, &open, &|state| !open(state)) else { return };
        let (ceiling, mut floor) = (span.ceiling, span.floor);
        if ceiling.is_none() && floor.is_none() {
            return;
        }
        let at = |y: i32| BlockPos::new(p.x, y, p.z);
        if random.f32() < wetness
            && let Some(y) = floor
            && self.holds_pool(region, at(y))
        {
            floor = Some(y - 1);
            region.set(at(y), blocks.water);
        }
        let lava = |region: &Region<'_>, y: i32| region.tables.is(region.get(at(y)), blocks.lava);

        let hangs = random.f64() < chance;
        let mut upper = 0;
        if let Some(y) = ceiling.filter(|y| hangs && !lava(region, *y)) {
            let layers = self.thickness.get(random);
            self.cover(region, at(y), layers, UP);
            let max = floor.map_or(height, |floor| height.min(y - floor));
            upper = self.length(random, dx, dz, density, max);
        }
        let stands = random.f64() < chance;
        let mut lower = 0;
        if let Some(y) = floor.filter(|y| stands && !lava(region, *y)) {
            let layers = self.thickness.get(random);
            self.cover(region, at(y), layers, DOWN);
            lower = match ceiling {
                Some(_) => (upper + random.between(-self.max_difference, self.max_difference)).max(0),
                None => self.length(random, dx, dz, density, height),
            };
        }

        let gap = ceiling.zip(floor).map(|(ceiling, floor)| ceiling - floor - 1);
        if let Some((ceiling, floor)) = ceiling.zip(floor)
            && ceiling - upper <= floor + lower
        {
            // Beide wuerden sich ueberschneiden, also treffen sie sich dazwischen.
            let (lowest, highest) = ((ceiling - upper).max(floor + 1), (floor + lower).min(ceiling - 1));
            let bottom = random.between(lowest, highest + 1);
            (upper, lower) = (ceiling - bottom, bottom - 1 - floor);
        }
        let merged = random.coin() && upper > 0 && lower > 0 && gap == Some(upper + lower);
        if let Some(y) = ceiling {
            self.material.grow(region, at(y - 1), DOWN, upper, merged);
        }
        if let Some(y) = floor {
            self.material.grow(region, at(y + 1), UP, lower, merged);
        }
    }
}

impl Feature for Cluster {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        if !region.is_empty_or_water(p) {
            return false;
        }
        let height = self.height.get(random);
        let wetness = self.wetness.get(random);
        let density = self.density.get(random);
        let (rx, rz) = (self.radius.get(random), self.radius.get(random));
        for dx in -rx..=rx {
            for dz in -rz..=rz {
                let inward = (rx - dx.abs()).min(rz - dz.abs()) as f32;
                let chance = f64::from(ramp(inward, self.edge_reach as f32, [self.edge_chance, 1.0]));
                self.column(region, random, p.offset(dx, 0, dz), [dx, dz], wetness, chance, height, density);
            }
        }
        true
    }
}

/// Maechtige Saeulen aus Tropfstein.
pub struct Pillar {
    search: i32,
    radius: Ints,
    height_scale: Floats,
    max_ratio: f32,
    bluntness: [Floats; 2],
    wind: Floats,
    windy_radius: i32,
    windy_bluntness: f32,
    replaceable: BlockSet,
}

struct Cone {
    root: BlockPos,
    /// Haengt von der Decke
    hangs: bool,
    radius: i32,
    bluntness: f64,
    scale: f64,
}

impl Cone {
    /// Laenge im Abstand `distance` von der Mitte.
    fn length(&self, distance: f32) -> i32 {
        let radius = f64::from(self.radius);
        let r = f64::from(distance).max(self.bluntness) / radius * 0.384;
        let curve = 0.75 * r.powf(4.0 / 3.0) - r.powf(2.0 / 3.0) - 1.0 / 3.0 * r.ln();
        ((self.scale * curve).max(0.0) / 0.384 * radius) as i32
    }

    /// Rueckt die Wurzel ins Gestein, bis der Rand rundum eingebettet ist.
    fn embed(&mut self, region: &Region<'_>, wind: &Wind) -> bool {
        while self.radius > 1 {
            let mut root = self.root;
            for _ in 0..self.length(0.0).min(10) {
                if region.tables.is(region.get(root), region.tables.blocks.lava) {
                    return false;
                }
                if is_embedded(region, wind.bend(root), self.radius) {
                    self.root = root;
                    return true;
                }
                root = root.step(if self.hangs { UP } else { DOWN });
            }
            self.radius /= 2;
        }
        false
    }

    fn build(&self, region: &mut Region<'_>, random: &mut Random, wind: &Wind) {
        let r = self.radius;
        for (dx, dz) in (-r..=r).flat_map(|dx| (-r..=r).map(move |dz| (dx, dz))) {
            let distance = ((dx * dx + dz * dz) as f32).sqrt();
            if distance > r as f32 {
                continue;
            }
            let mut length = self.length(distance);
            if length <= 0 {
                continue;
            }
            if random.f32() < 0.2 {
                length = (length as f32 * between(random, 0.8, 1.0)) as i32;
            }
            let mut p = self.root.offset(dx, 0, dz);
            let limit = if self.hangs { i32::MAX } else { region.height(RAW_SURFACE, p.x, p.z) };
            let mut open = false;
            for _ in 0..length {
                if p.y >= limit {
                    break;
                }
                let at = wind.bend(p);
                if is_open(region, at) {
                    open = true;
                    region.set(at, region.tables.blocks.dripstone_block);
                } else if open && region.tables.base_stone.contains(region.tables.block(region.get(at))) {
                    break;
                }
                p = p.step(if self.hangs { DOWN } else { UP });
            }
        }
    }
}

/// Wind drueckt Saeulen zur Seite.
struct Wind {
    origin: i32,
    speed: Option<[f64; 2]>,
    max: i32,
}

impl Wind {
    fn bend(&self, p: BlockPos) -> BlockPos {
        let Some([x, z]) = self.speed else { return p };
        let height = f64::from(self.origin - p.y);
        let [dx, dz] = [x, z].map(|speed| ((speed * height).floor() as i32).clamp(-self.max, self.max));
        p.offset(dx, 0, dz)
    }
}

fn is_embedded(region: &Region<'_>, center: BlockPos, radius: i32) -> bool {
    if is_open(region, center) {
        return false;
    }
    let mut angle = 0.0f32;
    while angle < TAU {
        let dx = (cos(f64::from(angle)) * radius as f32) as i32;
        let dz = (sin(f64::from(angle)) * radius as f32) as i32;
        if is_open(region, center.offset(dx, 0, dz)) {
            return false;
        }
        angle += 6.0 / radius as f32;
    }
    true
}

impl Pillar {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let floats = |key: &str| Floats::parse(field(json, key)?);
        Ok(Self {
            search: int_or(json, "floor_to_ceiling_search_range", 30),
            radius: Ints::parse(field(json, "column_radius")?)?,
            height_scale: floats("height_scale")?,
            max_ratio: float(json, "max_column_radius_to_cave_height_ratio")?,
            bluntness: [floats("stalactite_bluntness")?, floats("stalagmite_bluntness")?],
            wind: floats("wind_speed")?,
            windy_radius: int(json, "min_radius_for_wind")?,
            windy_bluntness: float(json, "min_bluntness_for_wind")?,
            replaceable: block_set(library.data, field(json, "replaceable_blocks")?)?,
        })
    }
}

impl Feature for Pillar {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        if !region.is_empty_or_water(p) {
            return false;
        }
        let (tables, blocks) = (region.tables, region.tables.blocks);
        let open = |state| tables.data.is_air(state) || tables.is(state, blocks.water);
        let edge = |state| {
            tables.is(state, blocks.dripstone_block)
                || tables.is(state, blocks.lava)
                || self.replaceable.contains(tables.block(state))
        };
        let Some(span) = region.scan(p, self.search, &open, &edge) else { return false };
        let Some((ceiling, floor)) = span.ceiling.zip(span.floor) else { return false };
        let height = ceiling - floor - 1;
        if height < 4 {
            return false;
        }
        let (least, most) = (self.radius.min(), self.radius.max());
        let widest = ((height as f32 * self.max_ratio) as i32).clamp(least, most);
        let radius = random.between(least, widest);
        let mut cone = |y: i32, hangs: bool| Cone {
            root: BlockPos::new(p.x, y, p.z),
            hangs,
            radius,
            bluntness: f64::from(self.bluntness[usize::from(!hangs)].get(random)),
            scale: f64::from(self.height_scale.get(random)),
        };
        let mut cones = [cone(ceiling - 1, true), cone(floor + 1, false)];
        let windy = |c: &Cone| c.radius >= self.windy_radius && c.bluntness >= f64::from(self.windy_bluntness);
        let mut wind = Wind { origin: p.y, speed: None, max: 0 };
        if cones.iter().all(windy) {
            let speed = self.wind.get(random);
            let direction = f64::from(between(random, 0.0, PI));
            wind.speed = Some([cos(direction) * speed, sin(direction) * speed].map(f64::from));
            wind.max = 16 - radius;
        }
        let embedded = cones.each_mut().map(|cone| cone.embed(region, &wind));
        for (cone, embedded) in cones.iter().zip(embedded) {
            if embedded {
                cone.build(region, random, &wind);
            }
        }
        true
    }
}
