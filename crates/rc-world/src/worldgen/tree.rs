//! Baeume, stehend und umgestuerzt.

use rc_data::BlockSet;
use rc_protocol::BlockPos;
use serde_json::Value;

use super::cells::{Bounds, Cells};
use super::decorator::{Decorator, Scene};
use super::feature::{Feature, Library};
use super::foliage::Crown;
use super::predicate::{Provider, block_set};
use super::random::Random;
use super::region::Region;
use super::shape::{ALL, AXES, DOWN, Filled, HORIZONTAL, UP, axis};
use super::trunk::Trunk;
use super::values::{Ints, field, flag, float, int, int_or, kind};
use super::{MAX_Y, MIN_Y};

type Result<T> = std::result::Result<T, String>;

pub struct Tree {
    wood: Provider,
    trunk: Trunk,
    foliage: Provider,
    crown: Crown,
    /// Erde unter dem Stamm
    ground: Provider,
    roots: Option<Roots>,
    room: Room,
    decorators: Vec<Decorator>,
    ignores_vines: bool,
}

/// Platz, den ein Baum in jeder Hoehe braucht.
struct Room {
    /// Unterhalb davon gilt der erste Radius.
    limit: i32,
    /// So viele Schichten unter der Spitze beginnt der letzte Radius.
    upper: Option<i32>,
    radii: [i32; 3],
    /// Ein Baum mit weniger Platz schrumpft bis auf diese Hoehe.
    shrinks_to: Option<i32>,
}

impl Room {
    fn parse(json: &Value) -> Result<Self> {
        let (upper, middle) = match kind(json)? {
            "two_layers_feature_size" => (None, 0),
            "three_layers_feature_size" => (Some(int_or(json, "upper_limit", 1)), int_or(json, "middle_size", 1)),
            other => return Err(format!("Unbekannter Platzbedarf {other}")),
        };
        Ok(Self {
            limit: int_or(json, "limit", 1),
            upper,
            radii: [int_or(json, "lower_size", 0), middle, int_or(json, "upper_size", 1)],
            shrinks_to: json.get("min_clipped_height").and_then(Value::as_i64).map(|height| height as i32),
        })
    }

    fn radius(&self, height: i32, y: i32) -> i32 {
        let [lower, middle, upper] = self.radii;
        match self.upper {
            _ if y < self.limit => lower,
            Some(from_top) if y < height - from_top => middle,
            _ => upper,
        }
    }
}

/// Stelzwurzeln der Mangroven.
struct Roots {
    /// Hoehe des Stamms ueber dem Boden
    lift: Ints,
    states: Provider,
    /// Moos auf den Wurzeln
    above: Option<(f32, Provider)>,
    through: BlockSet,
    muddy_in: BlockSet,
    muddy: Provider,
    max_width: i32,
    max_length: i32,
    skew: f32,
}

impl Roots {
    fn parse(library: &Library<'_>, json: &Value) -> Result<Self> {
        let placement = field(json, "mangrove_root_placement")?;
        let above = json.get("above_root_placement").map(|above| {
            Ok::<_, String>((
                float(above, "above_root_placement_chance")?,
                library.provider(above, "above_root_provider")?,
            ))
        });
        Ok(Self {
            lift: Ints::parse(field(json, "trunk_offset_y")?)?,
            states: library.provider(json, "root_provider")?,
            above: above.transpose()?,
            through: block_set(library.data, field(placement, "can_grow_through")?)?,
            muddy_in: block_set(library.data, field(placement, "muddy_roots_in")?)?,
            muddy: library.provider(placement, "muddy_roots_provider")?,
            max_width: int(placement, "max_root_width")?,
            max_length: int(placement, "max_root_length")?,
            skew: float(placement, "random_skew_chance")?,
        })
    }

    fn fits(&self, site: &Site<'_, '_>, p: BlockPos) -> bool {
        site.is_open(p) || self.through.contains(site.block(p))
    }

    fn grow(&self, site: &mut Site<'_, '_>, p: BlockPos, trunk: BlockPos) -> bool {
        if !(p.y..trunk.y).all(|y| self.fits(site, BlockPos::new(p.x, y, p.z))) {
            return false;
        }
        let mut roots = vec![trunk.step(DOWN)];
        for face in HORIZONTAL {
            let mut arm = Vec::new();
            if !self.reach(site, trunk.step(face), face, trunk, &mut arm, 0) {
                return false;
            }
            roots.append(&mut arm);
            roots.push(trunk.step(face));
        }
        for p in roots {
            if self.muddy_in.contains(site.block(p)) {
                site.root(p, &self.muddy);
            } else if self.fits(site, p) {
                site.root(p, &self.states);
                if let Some((chance, states)) = &self.above
                    && site.random.f32() < *chance
                    && site.region.is_air(p.step(UP))
                {
                    site.root(p.step(UP), states);
                }
            }
        }
        true
    }

    /// Verfolgt eine Wurzel bis zum Boden. Schlaegt fehl, wenn sie zu lang wuerde.
    fn reach(
        &self,
        site: &mut Site<'_, '_>,
        p: BlockPos,
        face: usize,
        trunk: BlockPos,
        arm: &mut Vec<BlockPos>,
        layer: i32,
    ) -> bool {
        if layer == self.max_length || arm.len() as i32 > self.max_length {
            return false;
        }
        let (below, beside) = (p.step(DOWN), p.step(face));
        let width = (p.x - trunk.x).abs() + (p.y - trunk.y).abs() + (p.z - trunk.z).abs();
        let (first, second) = if width > self.max_width {
            (below, None)
        } else if width > self.max_width - 3 {
            (below, (site.random.f32() < self.skew).then(|| beside.step(DOWN)))
        } else if site.random.f32() < self.skew || !site.random.coin() {
            (below, None)
        } else {
            (beside, None)
        };
        for next in std::iter::once(first).chain(second) {
            if self.fits(site, next) {
                arm.push(next);
                if !self.reach(site, next, face, trunk, arm, layer + 1) {
                    return false;
                }
            }
        }
        true
    }
}

/// Baustelle eines Baums. Merkt sich, was schon steht.
pub struct Site<'a, 'r> {
    pub region: &'a mut Region<'r>,
    pub random: &'a mut Random,
    tree: &'a Tree,
    roots: Cells,
    logs: Cells,
    pub leaves: Cells,
}

impl Site<'_, '_> {
    fn block(&self, p: BlockPos) -> u16 {
        self.region.tables.block(self.region.get(p))
    }

    /// Luft oder Bewuchs, der einem Baum weicht
    fn is_open(&self, p: BlockPos) -> bool {
        let state = self.region.get(p);
        self.region.tables.data.is_air(state) || self.region.tables.tree_space.contains(self.region.tables.block(state))
    }

    fn accepts_log(&self, p: BlockPos) -> bool {
        self.is_open(p) || self.tree.trunk.through.contains(self.block(p))
    }

    pub fn is_free(&self, p: BlockPos) -> bool {
        self.accepts_log(p) || self.region.tables.logs.contains(self.block(p))
    }

    pub fn is_air_or_leaves(&self, p: BlockPos) -> bool {
        self.region.is_air(p) || self.region.tables.leaves.contains(self.block(p))
    }

    /// Setzt einen Stammblock, wenn dort Platz ist.
    pub fn log(&mut self, p: BlockPos) -> bool {
        self.accepts_log(p) && {
            let state = self.tree.wood.state(self.region, self.random, p);
            self.put_log(p, state);
            true
        }
    }

    pub fn log_along(&mut self, p: BlockPos, axis: &str) {
        if self.accepts_log(p) {
            let state = self.tree.wood.state(self.region, self.random, p);
            self.put_log(p, self.region.tables.data.with(state, "axis", axis));
        }
    }

    fn put_log(&mut self, p: BlockPos, state: u16) {
        self.logs.insert(p);
        self.region.set_quietly(p, state);
    }

    /// Verwandelt den Boden unter dem Stamm.
    pub fn ground(&mut self, p: BlockPos) {
        if let Some(state) = self.tree.ground.choice(self.region, self.random, p) {
            self.put_log(p, state);
        }
    }

    fn root(&mut self, p: BlockPos, states: &Provider) {
        let state = states.state(self.region, self.random, p);
        let wet = if self.region.is_water(p) { "true" } else { "false" };
        self.roots.insert(p);
        self.region.set_quietly(p, self.region.tables.data.with(state, "waterlogged", wet));
    }

    fn put_leaf(&mut self, p: BlockPos, state: u16) {
        self.leaves.insert(p);
        self.region.set_quietly(p, state);
    }

    /// Setzt ein Blatt, wenn dort Platz ist.
    pub fn leaf(&mut self, p: BlockPos) -> bool {
        let data = self.region.tables.data;
        if data.prop(self.region.get(p), "persistent") == Some("true") || !self.is_open(p) {
            return false;
        }
        let state = self.tree.foliage.state(self.region, self.random, p);
        let wet = if self.region.is_water_source(p) { "true" } else { "false" };
        self.put_leaf(p, data.with(state, "waterlogged", wet));
        true
    }

    /// Ersetzt ein eben gesetztes Blatt durch einen liegenden Ast.
    pub fn branch_in_crown(&mut self, p: BlockPos, axis: &str) {
        if self.region.get(p) == self.tree.foliage.state(self.region, self.random, p) {
            let state = self.tree.wood.state(self.region, self.random, p);
            self.put_leaf(p, self.region.tables.data.with(state, "axis", axis));
        }
    }

    /// Hoehe, bis zu der rundum genug Platz ist.
    fn headroom(&self, p: BlockPos, height: i32) -> i32 {
        let vine = self.region.tables.blocks.vine;
        for y in 0..=height + 1 {
            let r = self.tree.room.radius(height, y);
            for (dx, dz) in (-r..=r).flat_map(|dx| (-r..=r).map(move |dz| (dx, dz))) {
                let p = p.offset(dx, y, dz);
                if !self.is_free(p) || !self.tree.ignores_vines && self.region.tables.is(self.region.get(p), vine) {
                    return y - 2;
                }
            }
        }
        height
    }

    fn grow(&mut self, p: BlockPos) -> bool {
        let tree = self.tree;
        let height = tree.trunk.height(self.random);
        let crown = tree.crown.height(self.random, height);
        let radius = tree.crown.radius(self.random, height - crown);
        let trunk = tree.roots.as_ref().map_or(p, |roots| p.offset(0, roots.lift.get(self.random), 0));
        if p.y.min(trunk.y) <= MIN_Y || p.y.max(trunk.y) + height + 1 > MAX_Y {
            return false;
        }
        let room = self.headroom(trunk, height);
        if room < height && tree.room.shrinks_to.is_none_or(|least| room < least) {
            return false;
        }
        if tree.roots.as_ref().is_some_and(|roots| !roots.grow(self, p, trunk)) {
            return false;
        }
        for tip in tree.trunk.grow(self, room, trunk) {
            tree.crown.grow(self, &tip, crown, radius);
        }
        true
    }
}

impl Tree {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let roots = json.get("root_placer").map(|roots| Roots::parse(library, roots));
        Ok(Self {
            wood: library.provider(json, "trunk_provider")?,
            trunk: Trunk::parse(library, field(json, "trunk_placer")?)?,
            foliage: library.provider(json, "foliage_provider")?,
            crown: Crown::parse(field(json, "foliage_placer")?)?,
            ground: library.provider(json, "below_trunk_provider")?,
            roots: roots.transpose()?,
            room: Room::parse(field(json, "minimum_size")?)?,
            decorators: Decorator::parse_all(library, json, "decorators")?,
            ignores_vines: flag(json, "ignore_vines"),
        })
    }
}

impl Feature for Tree {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let empty = Cells::default;
        let mut site = Site { region, random, tree: self, roots: empty(), logs: empty(), leaves: empty() };
        if !site.grow(p) || site.logs.is_empty() && site.leaves.is_empty() {
            return false;
        }
        let Site { roots, logs, leaves, .. } = site;
        let mut placed = empty();
        if !self.decorators.is_empty() {
            let mut scene = Scene::new(region, random, [&logs, &leaves, &roots]);
            self.decorators.iter().for_each(|decorator| decorator.place(&mut scene));
            placed = scene.placed;
        }
        let all = roots.iter().chain(logs.iter()).chain(leaves.iter()).chain(placed.iter());
        let Some(bounds) = Bounds::around(all) else { return false };
        let filled = measure_leaves(region, bounds, &logs, placed.iter().chain(roots.iter()));
        region.settle_edges(bounds, &filled);
        true
    }
}

/// Traegt in alle Blaetter ihren Abstand zum naechsten Stamm ein.
fn measure_leaves(
    region: &mut Region<'_>,
    bounds: Bounds,
    logs: &Cells,
    others: impl Iterator<Item = BlockPos>,
) -> Filled {
    const DISTANCES: [&str; 7] = ["0", "1", "2", "3", "4", "5", "6"];
    let mut filled = Filled::new(bounds);
    others.filter(|p| bounds.contains(*p)).for_each(|p| filled.insert(p));
    let mut levels: [Cells; 7] = std::array::from_fn(|_| Cells::default());
    levels[0].extend(logs.iter());
    let mut nearest = 0;
    while nearest < levels.len() {
        let Some(p) = levels[nearest].pop() else {
            nearest += 1;
            continue;
        };
        if !bounds.contains(p) {
            continue;
        }
        if nearest != 0 {
            let state = region.tables.data.with(region.get(p), "distance", DISTANCES[nearest]);
            region.set_quietly(p, state);
        }
        filled.insert(p);
        for near in ALL.into_iter().map(|face| p.step(face)) {
            if !bounds.contains(near) || filled.contains(near) {
                continue;
            }
            // Ein Feld kann in zwei Stufen landen, dann gilt die zuletzt bearbeitete.
            if let Some(distance) = region.tables.leaf_distance(region.get(near)) {
                let next = distance.min(nearest + 1);
                if next < levels.len() {
                    levels[next].insert(near);
                    nearest = nearest.min(next);
                }
            }
        }
    }
    filled
}

/// Ein Stumpf mit dem umgestuerzten Stamm daneben.
pub struct Fallen {
    wood: Provider,
    length: Ints,
    stump: Vec<Decorator>,
    log: Vec<Decorator>,
}

impl Fallen {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            wood: library.provider(json, "trunk_provider")?,
            length: Ints::parse(field(json, "log_length")?)?,
            stump: Decorator::parse_all(library, json, "stump_decorators")?,
            log: Decorator::parse_all(library, json, "log_decorators")?,
        })
    }

    fn put(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos, axis: Option<&str>) {
        let state = self.wood.state(region, random, p);
        region.set(p, axis.map_or(state, |axis| region.tables.data.with(state, "axis", axis)));
        region.mark_above(p);
    }

    fn decorate(region: &mut Region<'_>, random: &mut Random, logs: &Cells, decorators: &[Decorator]) {
        if !decorators.is_empty() {
            let none = Cells::default();
            let mut scene = Scene::new(region, random, [logs, &none, &none]);
            decorators.iter().for_each(|decorator| decorator.place(&mut scene));
        }
    }
}

impl Feature for Fallen {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        self.put(region, random, p, None);
        let mut logs = Cells::default();
        logs.insert(p);
        Self::decorate(region, random, &logs, &self.stump);

        let face = *random.pick(&HORIZONTAL);
        let length = self.length.get(random) - 2;
        let mut start = p.steps(face, 2 + random.below(2)).step(UP);
        let open = |region: &Region<'_>, p: BlockPos| {
            region.is_air(p) || region.tables.tree_space.contains(region.tables.block(region.get(p)))
        };
        let grounded = |region: &Region<'_>, p: BlockPos| region.is_sturdy(p.step(DOWN), UP);
        for _ in 0..6 {
            if open(region, start) && grounded(region, start) {
                break;
            }
            start = start.step(DOWN);
        }
        let mut gap = 0;
        for p in (0..length).map(|i| start.steps(face, i)) {
            gap = if grounded(region, p) { 0 } else { gap + 1 };
            if !open(region, p) || gap > 2 {
                return true;
            }
        }
        let mut logs = Cells::default();
        for p in (0..length).map(|i| start.steps(face, i)) {
            self.put(region, random, p, Some(AXES[axis(face)]));
            logs.insert(p);
        }
        Self::decorate(region, random, &logs, &self.log);
        true
    }
}
