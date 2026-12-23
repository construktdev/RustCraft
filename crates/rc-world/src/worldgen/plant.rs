//! Bewuchs ohne Baeume: einzelne Pflanzen, Saeulen, Moosflaechen, Wurzeln, Pilze und Korallen.

use std::sync::Arc;

use rc_data::{BlockSet, state_flags};
use rc_protocol::BlockPos;
use serde_json::Value;

use super::cells::{Cells, block_box};
use super::feature::{Feature, Library};
use super::placement::Placed;
use super::predicate::{Provider, Test, block_set};
use super::proto::SURFACE;
use super::random::Random;
use super::region::Region;
use super::shape::{
    DOWN, EAST, FACES, HORIZONTAL, NORTH, SOUTH, UP, WEST, clockwise, counterclockwise, face_of, opposite,
};
use super::values::{Ints, field, flag, float, int, int_or, kind, list, text};
use super::{MAX_Y, MIN_Y};

type Result<T> = std::result::Result<T, String>;

const fn yes_no(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// Ein Block, zweiteilige Pflanzen und Moosteppiche eingeschlossen.
pub struct Single {
    states: Provider,
    wakes: bool,
}

impl Single {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self { states: library.provider(json, "to_place")?, wakes: flag(json, "schedule_tick") })
    }
}

impl Feature for Single {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let data = region.tables.data;
        let Some(state) = self.states.choice(region, random, p) else { return false };
        if !region.survives(state, p) {
            return false;
        }
        let kind = &*data.block(state).kind;
        if matches!(kind, "DoublePlantBlock" | "TallFlowerBlock" | "TallSeagrassBlock" | "SmallDripleafBlock") {
            let top = p.step(UP);
            let above = region.get(top);
            let fluid = |state: u16| {
                let i = usize::from(state);
                (data.fluid[i], data.fluid_level[i], data.has(state, state_flags::FLUID_SOURCE))
            };
            if !data.is_air(above) && (fluid(above) != fluid(state) || !data.has(above, state_flags::REPLACEABLE)) {
                return false;
            }
            for (p, half) in [(p, "lower"), (top, "upper")] {
                let half = data.with(state, "half", half);
                let wet = region.is_water(p);
                region.set(p, data.with(half, "waterlogged", yes_no(wet)));
            }
        } else if kind == "MossyCarpetBlock" {
            region.drape(p);
        } else {
            region.set(p, state);
        }
        if self.wakes {
            region.wake(p);
        }
        true
    }
}

impl Region<'_> {
    /// Legt einen Moosteppich aus, der an den Waenden ringsum hochklettert.
    fn drape(&mut self, p: BlockPos) {
        let data = self.tables.data;
        let carpet = self.tables.blocks.pale_moss_carpet;
        let base = self.draped(data.with(carpet, "bottom", "true"), p, true);
        self.set(p, base);

        let top = p.step(UP);
        let old = self.get(top);
        let own = self.tables.is(old, carpet);
        if own && data.prop(old, "bottom") == Some("true") || !own && !data.has(old, state_flags::REPLACEABLE) {
            return;
        }
        let mut upper = self.draped(data.with(carpet, "bottom", "false"), top, true);
        for face in HORIZONTAL {
            if data.prop(upper, FACES[face]) != Some("none") && !self.random.coin() {
                upper = data.with(upper, FACES[face], "none");
            }
        }
        if self.is_draped(upper) && upper != old {
            self.set(top, upper);
            let base = self.draped(base, p, true);
            self.set(p, base);
        }
    }
}

/// Uebereinander gestapelte Bloecke wie Kakteen, Zuckerrohr und Seetang.
pub struct Column {
    layers: Vec<(Ints, Provider)>,
    face: usize,
    allowed: Test,
    keep_tip: bool,
}

impl Column {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let layers = list(json, "layers")?
            .iter()
            .map(|layer| Ok((Ints::parse(field(layer, "height")?)?, library.provider(layer, "provider")?)));
        Ok(Self {
            layers: layers.collect::<Result<_>>()?,
            face: face_of(text(json, "direction")?).ok_or("Unbekannte Richtung")?,
            allowed: Test::parse(library.data, field(json, "allowed_placement")?)?,
            keep_tip: flag(json, "prioritize_tip"),
        })
    }
}

impl Feature for Column {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, mut p: BlockPos) -> bool {
        let mut heights: Vec<i32> = self.layers.iter().map(|(height, _)| height.get(random)).collect();
        let total: i32 = heights.iter().sum();
        if total == 0 {
            return false;
        }
        if let Some(room) = (0..total).find(|i| !self.allowed.holds(region, p.steps(self.face, i + 1))) {
            let mut excess = total - room;
            let shorten = |height: &mut i32| {
                let cut = excess.min(*height);
                *height -= cut;
                excess -= cut;
            };
            if self.keep_tip {
                heights.iter_mut().for_each(shorten);
            } else {
                heights.iter_mut().rev().for_each(shorten);
            }
        }
        for (height, (_, states)) in heights.into_iter().zip(&self.layers) {
            for _ in 0..height {
                let state = states.state(region, random, p);
                region.set(p, state);
                p = p.step(self.face);
            }
        }
        true
    }
}

/// Haufen aus Heu, Eis oder Kuerbissen in Doerfern.
pub struct Pile {
    states: Provider,
}

impl Pile {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self { states: library.provider(json, "state_provider")? })
    }
}

impl Feature for Pile {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        if p.y < MIN_Y + 5 {
            return false;
        }
        let xr = 2 + random.below(2);
        let zr = 2 + random.below(2);
        for at in block_box(p.offset(-xr, 0, -zr), p.offset(xr, 1, zr)) {
            let distance = (p.x - at.x).pow(2) + (p.z - at.z).pow(2);
            let near = distance as f32 <= random.f32() * 10.0 - random.f32() * 6.0;
            if !near && f64::from(random.f32()) >= 0.031 || !region.is_air(at) {
                continue;
            }
            let below = at.step(DOWN);
            let ground = region.get(below);
            let path = region.tables.is(ground, region.tables.blocks.dirt_path);
            if if path { random.coin() } else { region.tables.data.is_sturdy(ground, UP) } {
                let state = self.states.state(region, random, at);
                region.set_quietly(at, state);
            }
        }
        true
    }
}

/// Moos- und Lehmflaechen in Hoehlen, mit Pflanzen darauf.
pub struct Patch {
    replaceable: BlockSet,
    ground: Provider,
    plants: Arc<Placed>,
    /// Richtung ins Gestein
    inwards: usize,
    depth: Ints,
    extra_depth: f32,
    range: i32,
    chance: f32,
    radius: Ints,
    edge: f32,
    /// Fuellt die Flaeche mit Wasser.
    wet: bool,
}

impl Patch {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            replaceable: block_set(library.data, field(json, "replaceable")?)?,
            ground: library.provider(json, "ground_state")?,
            plants: library.placed(field(json, "vegetation_feature")?)?,
            inwards: if text(json, "surface")? == "ceiling" { UP } else { DOWN },
            depth: Ints::parse(field(json, "depth")?)?,
            extra_depth: float(json, "extra_bottom_block_chance")?,
            range: int(json, "vertical_range")?,
            chance: float(json, "vegetation_chance")?,
            radius: Ints::parse(field(json, "xz_radius")?)?,
            edge: float(json, "extra_edge_column_chance")?,
            wet: kind(json)? == "waterlogged_vegetation_patch",
        })
    }

    /// Ersetzt den Boden und liefert die Orte seiner Oberflaeche.
    fn cover(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos, [xr, zr]: [i32; 2]) -> Cells {
        let outwards = opposite(self.inwards);
        let mut cells = Cells::default();
        for (dx, dz) in (-xr..=xr).flat_map(|dx| (-zr..=zr).map(move |dz| (dx, dz))) {
            let (x_edge, z_edge) = (dx.abs() == xr, dz.abs() == zr);
            if x_edge && z_edge || (x_edge || z_edge) && (self.edge == 0.0 || random.f32() > self.edge) {
                continue;
            }
            let mut at = p.offset(dx, 0, dz);
            for _ in 0..self.range {
                if !region.is_air(at) {
                    break;
                }
                at = at.step(self.inwards);
            }
            for _ in 0..self.range {
                if region.is_air(at) {
                    break;
                }
                at = at.step(outwards);
            }
            let ground = at.step(self.inwards);
            if !region.is_air(at) || !region.is_sturdy(ground, outwards) {
                continue;
            }
            let depth = self.depth.get(random);
            let extra = self.extra_depth > 0.0 && random.f32() < self.extra_depth;
            if self.dig(region, random, ground, depth + i32::from(extra)) {
                cells.insert(ground);
            }
        }
        cells
    }

    fn dig(&self, region: &mut Region<'_>, random: &mut Random, mut p: BlockPos, depth: i32) -> bool {
        for i in 0..depth {
            let state = self.ground.state(region, random, p);
            let old = region.get(p);
            if region.tables.is(state, old) {
                continue;
            }
            if !self.replaceable.contains(region.tables.block(old)) {
                return i != 0;
            }
            region.set(p, state);
            p = p.step(self.inwards);
        }
        true
    }
}

impl Feature for Patch {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let radius = [0; 2].map(|_: i32| self.radius.get(random) + 1);
        let mut cells = self.cover(region, random, p, radius);
        if self.wet {
            let tight = |p: &BlockPos| {
                let mut sides = [NORTH, EAST, SOUTH, WEST, DOWN].into_iter();
                sides.all(|face| region.is_sturdy(p.step(face), opposite(face)))
            };
            let mut inner = Cells::default();
            inner.extend(cells.iter().filter(tight));
            cells = inner;
            for p in cells.iter() {
                region.set(p, region.tables.blocks.water);
            }
        }
        for p in cells.iter() {
            if self.chance <= 0.0 || random.f32() >= self.chance {
                continue;
            }
            if !self.wet {
                self.plants.place(region, random, p.step(opposite(self.inwards)));
            } else if self.plants.place(region, random, p) {
                let plant = region.get(p);
                if region.tables.data.prop(plant, "waterlogged") == Some("false") {
                    region.set(p, region.tables.data.with(plant, "waterlogged", "true"));
                }
            }
        }
        !cells.is_empty()
    }
}

/// Ein Baum an der Oberflaeche, dessen Wurzeln bis in die Hoehle darunter reichen.
pub struct Roots {
    tree: Arc<Placed>,
    allowed: Test,
    space: i32,
    water: i32,
    level_distance: i32,
    max_deviation: i32,
    radius: i32,
    replaceable: BlockSet,
    ground: Provider,
    attempts: i32,
    height: i32,
    hanging_radius: i32,
    hanging_span: i32,
    hanging: Provider,
    hanging_attempts: i32,
}

impl Roots {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            tree: library.placed(field(json, "feature")?)?,
            allowed: Test::parse(library.data, field(json, "allowed_tree_position")?)?,
            space: int(json, "required_vertical_space_for_tree")?,
            water: int(json, "allowed_vertical_water_for_tree")?,
            level_distance: int_or(json, "level_test_distance", 0),
            max_deviation: int_or(json, "max_level_deviation", 0),
            radius: int(json, "root_radius")?,
            replaceable: block_set(library.data, field(json, "root_replaceable")?)?,
            ground: library.provider(json, "root_state_provider")?,
            attempts: int(json, "root_placement_attempts")?,
            height: int(json, "root_column_max_height")?,
            hanging_radius: int(json, "hanging_root_radius")?,
            hanging_span: int(json, "hanging_roots_vertical_span")?,
            hanging: library.provider(json, "hanging_root_state_provider")?,
            hanging_attempts: int(json, "hanging_root_placement_attempts")?,
        })
    }

    fn has_space(&self, region: &Region<'_>, p: BlockPos) -> bool {
        let free = |i: i32| {
            let at = p.offset(0, i, 0);
            region.is_air(at) || i < self.water && region.is_water(at)
        };
        let even = |face: usize| {
            let side = p.steps(face, self.level_distance);
            let by = self.max_deviation;
            !region.is_air(side.offset(0, -by, 0)) && region.is_air(side.offset(0, by, 0))
        };
        (1..=self.space).all(free) && (self.level_distance <= 0 || [SOUTH, WEST, NORTH, EAST].into_iter().all(even))
    }

    /// Setzt den Baum und die Erdsaeule darunter.
    fn grow(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        for y in 0..self.height {
            let at = p.offset(0, y + 1, 0);
            if region.height(SURFACE, at.x, at.z) < at.y {
                return false;
            }
            if !self.allowed.holds(region, at) || !self.has_space(region, at) {
                continue;
            }
            let below = region.get(at.step(DOWN));
            let data = region.tables.data;
            if data.fluid[usize::from(below)] == 2 || !data.has(below, state_flags::SOLID) {
                return false;
            }
            if self.tree.place(region, random, at) {
                for (dy, _) in (0..y).flat_map(|dy| (0..self.attempts).map(move |i| (dy, i))) {
                    let r = self.radius;
                    let dx = random.below(r) - random.below(r);
                    let root = p.offset(dx, dy, random.below(r) - random.below(r));
                    if self.replaceable.contains(region.tables.block(region.get(root))) {
                        let state = self.ground.state(region, random, root);
                        region.set(root, state);
                    }
                }
                return true;
            }
        }
        false
    }
}

impl Feature for Roots {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        if !region.is_air(p) {
            return false;
        }
        if self.grow(region, random, p) {
            for _ in 0..self.hanging_attempts {
                let (r, span) = (self.hanging_radius, self.hanging_span);
                let dx = random.below(r) - random.below(r);
                let dy = random.below(span) - random.below(span);
                let at = p.offset(dx, dy, random.below(r) - random.below(r));
                if region.is_air(at) {
                    let state = self.hanging.state(region, random, at);
                    if region.survives(state, at) && region.is_sturdy(at.step(UP), DOWN) {
                        region.set(at, state);
                    }
                }
            }
        }
        true
    }
}

pub struct Vines;

impl Vines {
    pub const fn parse(_: &mut Library<'_>, _: &Value) -> Result<Self> {
        Ok(Self)
    }
}

impl Feature for Vines {
    fn place(&self, region: &mut Region<'_>, _: &mut Random, p: BlockPos) -> bool {
        if !region.is_air(p) {
            return false;
        }
        let held = [UP, NORTH, SOUTH, WEST, EAST].into_iter().find(|face| region.attaches(p, *face));
        held.is_some_and(|face| region.set(p, region.tables.data.with(region.tables.blocks.vine, FACES[face], "true")))
    }
}

pub struct Bamboo {
    podzol: f32,
    grounds: BlockSet,
}

impl Bamboo {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let grounds = library.data.block_set("beneath_bamboo_podzol_replaceable");
        Ok(Self { podzol: float(json, "probability")?, grounds })
    }
}

impl Feature for Bamboo {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let (data, blocks) = (region.tables.data, region.tables.blocks);
        if !region.is_air(p) {
            return false;
        }
        if !region.survives(blocks.bamboo, p) {
            return true;
        }
        let height = random.below(12) + 5;
        if random.f32() < self.podzol {
            let r = random.below(4) + 1;
            for (dx, dz) in (-r..=r).flat_map(|dx| (-r..=r).map(move |dz| (dx, dz))) {
                let (x, z) = (p.x + dx, p.z + dz);
                let ground = BlockPos::new(x, region.height(SURFACE, x, z) - 1, z);
                if dx * dx + dz * dz <= r * r && self.grounds.contains(region.tables.block(region.get(ground))) {
                    region.set(ground, blocks.podzol);
                }
            }
        }
        let stalk = |leaves: &str, stage: &str| {
            data.with(data.with(data.with(blocks.bamboo, "age", "1"), "leaves", leaves), "stage", stage)
        };
        let mut top = p;
        while top.y - p.y < height && region.is_air(top) {
            region.set(top, stalk("none", "0"));
            top = top.step(UP);
        }
        if top.y - p.y >= 3 {
            region.set(top, stalk("large", "1"));
            region.set(top.offset(0, -1, 0), stalk("large", "0"));
            region.set(top.offset(0, -2, 0), stalk("small", "0"));
        }
        true
    }
}

/// Riesenpilze.
pub struct Mushroom {
    cap: Provider,
    stem: Provider,
    radius: i32,
    ground: Test,
    /// Flacher brauner statt gewoelbter roter Hut
    flat: bool,
    replaceable: BlockSet,
    leaves: BlockSet,
}

impl Mushroom {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            cap: library.provider(json, "cap_provider")?,
            stem: library.provider(json, "stem_provider")?,
            radius: int_or(json, "foliage_radius", 2),
            ground: Test::parse(library.data, field(json, "can_place_on")?)?,
            flat: kind(json)? == "huge_brown_mushroom",
            replaceable: library.data.block_set("replaceable_by_mushrooms"),
            leaves: library.data.block_set("leaves"),
        })
    }

    fn fits(&self, region: &Region<'_>, p: BlockPos, height: i32) -> bool {
        let free = |p: BlockPos| region.is_air(p) || self.leaves.contains(region.tables.block(region.get(p)));
        p.y > MIN_Y
            && p.y + height + 1 < MAX_Y
            && self.ground.holds(region, p.step(DOWN))
            && (0..=height).all(|dy| {
                let r = if self.flat && dy > 3 { self.radius } else { 0 };
                (-r..=r).all(|dx| (-r..=r).all(|dz| free(p.offset(dx, dy, dz))))
            })
    }

    fn put(&self, region: &mut Region<'_>, p: BlockPos, state: u16) {
        if region.is_air(p) || self.replaceable.contains(region.tables.block(region.get(p))) {
            region.set(p, state);
        }
    }

    /// Hutteil mit den Seiten, die nach aussen zeigen.
    fn cap(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos, by: [i32; 3], sides: &[(usize, bool)]) {
        let data = region.tables.data;
        let state = self.cap.state(region, random, p);
        let state = sides.iter().fold(state, |state, (face, open)| data.with(state, FACES[*face], yes_no(*open)));
        self.put(region, p.offset(by[0], by[1], by[2]), state);
    }
}

impl Feature for Mushroom {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let mut height = random.below(3) + 4;
        if random.below(12) == 0 {
            height *= 2;
        }
        if !self.fits(region, p, height) {
            return false;
        }
        let disc = |r: i32| (-r..=r).flat_map(move |dx| (-r..=r).map(move |dz| (dx, dz)));
        if self.flat {
            let r = self.radius;
            for (dx, dz) in disc(r) {
                let (x_edge, z_edge) = (dx.abs() == r, dz.abs() == r);
                if x_edge && z_edge {
                    continue;
                }
                let sides = [
                    (WEST, dx == -r || z_edge && dx == 1 - r),
                    (EAST, dx == r || z_edge && dx == r - 1),
                    (NORTH, dz == -r || x_edge && dz == 1 - r),
                    (SOUTH, dz == r || x_edge && dz == r - 1),
                ];
                self.cap(region, random, p, [dx, height, dz], &sides);
            }
        } else {
            for dy in height - 3..=height {
                let r = if dy < height { self.radius } else { self.radius - 1 };
                let center = self.radius - 2;
                for (dx, dz) in disc(r) {
                    if dy < height && (dx.abs() == r) == (dz.abs() == r) {
                        continue;
                    }
                    let sides = [
                        (UP, dy >= height - 1),
                        (WEST, dx < -center),
                        (EAST, dx > center),
                        (NORTH, dz < -center),
                        (SOUTH, dz > center),
                    ];
                    self.cap(region, random, p, [dx, dy, dz], &sides);
                }
            }
        }
        for dy in 0..height {
            let state = self.stem.state(region, random, p);
            self.put(region, p.offset(0, dy, 0), state);
        }
        true
    }
}

pub struct CoralTree(Arc<Placed>);

impl CoralTree {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        library.placed(field(json, "feature")?).map(Self)
    }
}

impl Feature for CoralTree {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let mut top = p;
        for _ in 0..random.below(3) + 1 {
            if !self.0.place(region, random, top) {
                return true;
            }
            top = top.step(UP);
        }
        let branches = random.below(3) + 2;
        let mut faces = HORIZONTAL;
        random.shuffle(&mut faces);
        for face in faces.into_iter().take(branches as usize) {
            let mut at = top.step(face);
            let mut segment = 0;
            for i in 0..random.below(5) + 2 {
                if !self.0.place(region, random, at) {
                    break;
                }
                segment += 1;
                at = at.step(UP);
                if i == 0 || segment >= 2 && random.f32() < 0.25 {
                    at = at.step(face);
                    segment = 0;
                }
            }
        }
        true
    }
}

pub struct CoralClaw(Arc<Placed>);

impl CoralClaw {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        library.placed(field(json, "feature")?).map(Self)
    }
}

impl Feature for CoralClaw {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        if !self.0.place(region, random, p) {
            return false;
        }
        let claw = *random.pick(&HORIZONTAL);
        let branches = random.below(2) + 2;
        let mut faces = [claw, clockwise(claw), counterclockwise(claw)];
        random.shuffle(&mut faces);
        for face in faces.into_iter().take(branches as usize) {
            let sideways = random.below(2) + 1;
            let mut at = p.step(face);
            let (segment, inward) = if face == claw {
                (claw, random.below(3) + 2)
            } else {
                at = at.step(UP);
                let segment = *random.pick(&[face, UP]);
                (segment, random.below(3) + 3)
            };
            for _ in 0..sideways {
                if !self.0.place(region, random, at) {
                    break;
                }
                at = at.step(segment);
            }
            at = at.step(opposite(segment)).step(UP);
            for _ in 0..inward {
                at = at.step(claw);
                if !self.0.place(region, random, at) {
                    break;
                }
                if random.f32() < 0.25 {
                    at = at.step(UP);
                }
            }
        }
        true
    }
}
