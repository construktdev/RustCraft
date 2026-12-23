//! Was an und unter Baeumen waechst: Ranken, Kakao, Bienennester, Pilze und Laub.

use std::sync::Arc;

use rc_data::{BlockSet, state_flags};
use rc_protocol::{BlockPos, Compound, Nbt};
use rustc_hash::FxHashSet;
use serde_json::Value;

use super::cells::{Cells, block_box};
use super::feature::{Feature, Library};
use super::predicate::Provider;
use super::proto::NO_LEAVES;
use super::random::Random;
use super::region::Region;
use super::shape::{ALL, DOWN, EAST, FACES, HORIZONTAL, NORTH, SOUTH, UP, WEST, clockwise, face_of, opposite};
use super::values::{float, int, int_or, kind, list};

type Result<T> = std::result::Result<T, String>;

pub enum Decorator {
    /// Boden rings um den Stamm, etwa Podsol unter Riesenfichten
    Ground(Provider),
    Leaves {
        chance: f32,
        /// Abstand, in dem kein zweites Stueck waechst
        apart: [i32; 2],
        states: Provider,
        /// So viele freie Bloecke braucht es darunter.
        room: i32,
        faces: Vec<usize>,
    },
    Logs {
        chance: f32,
        states: Provider,
        faces: Vec<usize>,
    },
    Beehive(f32),
    Cocoa(f32),
    CreakingHeart(f32, BlockSet),
    LeafVines(f32),
    TrunkVines,
    /// Haengemoos an Blaettern und Stamm, Moosflaeche am Boden
    PaleMoss([f32; 3], Arc<dyn Feature>),
    /// Laub und Blumen am Boden
    Litter {
        tries: i32,
        radius: i32,
        height: i32,
        states: Provider,
    },
    ShelfMushrooms(f32),
}

/// Der fertige Baum, wie ihn die Verzierungen sehen, jeweils von unten nach oben.
pub struct Scene<'a, 'r> {
    region: &'a mut Region<'r>,
    random: &'a mut Random,
    logs: Vec<BlockPos>,
    leaves: Vec<BlockPos>,
    roots: Vec<BlockPos>,
    pub placed: Cells,
}

impl<'a, 'r> Scene<'a, 'r> {
    pub fn new(region: &'a mut Region<'r>, random: &'a mut Random, [logs, leaves, roots]: [&Cells; 3]) -> Self {
        let upwards = |cells: &Cells| {
            let mut list: Vec<BlockPos> = cells.iter().collect();
            list.sort_by_key(|p| p.y);
            list
        };
        let [logs, leaves, roots] = [logs, leaves, roots].map(upwards);
        Self { region, random, logs, leaves, roots, placed: Cells::default() }
    }

    fn set(&mut self, p: BlockPos, state: u16) {
        self.placed.insert(p);
        self.region.set_quietly(p, state);
    }

    fn put(&mut self, p: BlockPos, states: &Provider) {
        let state = states.state(self.region, self.random, p);
        self.set(p, state);
    }

    fn shuffled(&mut self, mut list: Vec<BlockPos>) -> Vec<BlockPos> {
        self.random.shuffle(&mut list);
        list
    }

    /// Unterste Bloecke von Stamm oder Wurzeln, die niedrigsten zuerst.
    fn feet(&self) -> Vec<BlockPos> {
        match (self.logs.first(), self.roots.first()) {
            (_, None) => self.logs.clone(),
            (Some(log), Some(root)) if log.y == root.y => self.logs.iter().chain(&self.roots).copied().collect(),
            _ => self.roots.clone(),
        }
    }

    fn vine(&mut self, p: BlockPos, face: usize) {
        self.set(p, self.region.tables.data.with(self.region.tables.blocks.vine, FACES[face], "true"));
    }

    fn is_block(&self, p: BlockPos, sample: u16) -> bool {
        self.region.tables.is(self.region.get(p), sample)
    }

    /// Haengt Moos an, das zufaellig weit herabreicht.
    fn hang_moss(&mut self, mut p: BlockPos) {
        let (data, moss) = (self.region.tables.data, self.region.tables.blocks.pale_hanging_moss);
        while self.region.is_air(p.step(DOWN)) && self.random.f32() >= 0.5 {
            self.set(p, data.with(moss, "tip", "false"));
            p = p.step(DOWN);
        }
        self.set(p, data.with(moss, "tip", "true"));
    }

    fn ground_circle(&mut self, p: BlockPos, states: &Provider) {
        for (dx, dz) in (-2i32..=2).flat_map(|dx| (-2i32..=2).map(move |dz| (dx, dz))) {
            if dx.abs() == 2 && dz.abs() == 2 {
                continue;
            }
            for dy in (-3..=2).rev() {
                let at = p.offset(dx, dy, dz);
                if let Some(state) = states.choice(self.region, self.random, at) {
                    self.set(at, state);
                    break;
                }
                if dy < 0 && !self.region.is_air(at) {
                    break;
                }
            }
        }
    }

    fn accepts_mushroom(&self, p: BlockPos) -> bool {
        let water = self.region.tables.blocks.water;
        self.region.has(p, state_flags::REPLACEABLE)
            && !self.is_block(p, water)
            && !HORIZONTAL.iter().any(|face| self.is_block(p.step(*face), water))
    }

    fn mushroom(&mut self, p: BlockPos, face: usize) {
        let data = self.region.tables.data;
        let age = if self.random.below(2) == 0 { "0" } else { "1" };
        let state = data.with(self.region.tables.blocks.shelf_mushroom, "age", age);
        self.set(p, data.with(state, "facing", FACES[face]));
    }

    fn mushrooms(&mut self) {
        let shelf = self.region.tables.blocks.shelf_mushroom;
        let logs = self.logs.clone();
        let [first, last] = [logs[0], logs[logs.len() - 1]];
        if first.y == last.y {
            let faces = if first.x == last.x { [EAST, WEST] } else { [NORTH, SOUTH] };
            for (log, face) in logs.into_iter().flat_map(|log| faces.map(|face| (log, face))) {
                let p = log.step(face);
                if self.random.f32() <= 0.25
                    && self.accepts_mushroom(p)
                    && !HORIZONTAL
                        .iter()
                        .any(|f| self.is_block(p.step(*f), shelf) || self.is_block(log.step(*f), shelf))
                {
                    self.mushroom(p, face);
                }
            }
            return;
        }
        let face = *self.random.pick(&HORIZONTAL);
        for log in logs.into_iter().filter(|log| (1..=4).contains(&(log.y - first.y))) {
            for face in [face, clockwise(face)] {
                let p = log.step(face);
                if self.random.f32() <= 0.25 && self.accepts_mushroom(p) && !self.is_block(p.step(DOWN), shelf) {
                    self.mushroom(p, face);
                    break;
                }
            }
        }
    }

    fn beehive(&mut self) {
        let (Some(lowest), Some(highest)) = (self.logs.first(), self.logs.last()) else { return };
        let y = match self.leaves.first() {
            Some(leaf) => (leaf.y - 1).max(lowest.y + 1),
            None => (lowest.y + 1 + self.random.below(3)).min(highest.y),
        };
        let logs = self.logs.iter().filter(|log| log.y == y);
        let sides = logs.flat_map(|log| [EAST, SOUTH, WEST].map(|face| log.step(face))).collect();
        let free = |p: &BlockPos, region: &Region<'_>| region.is_air(*p) && region.is_air(p.step(SOUTH));
        let sides = self.shuffled(sides);
        let Some(p) = sides.into_iter().find(|p| free(p, self.region)) else { return };
        self.set(p, self.region.tables.data.with(self.region.tables.blocks.bee_nest, "facing", "south"));
        let bees = (0..2 + self.random.below(2)).map(|_| {
            let inside = self.random.below(599);
            let bee = Compound::new().with("id", Nbt::String("minecraft:bee".into()));
            let occupant = Compound::new().with("entity_data", Nbt::Compound(bee));
            Nbt::Compound(occupant.with("ticks_in_hive", Nbt::Int(inside)).with("min_ticks_in_hive", Nbt::Int(600)))
        });
        let bees = Nbt::List(bees.collect());
        let hive = Compound::new().with("id", Nbt::String("minecraft:beehive".into())).with("bees", bees);
        self.region.furnish(p, hive);
    }
}

fn faces(json: &Value) -> Result<Vec<usize>> {
    let face = |name: &Value| name.as_str().and_then(face_of).ok_or_else(|| format!("Unbekannte Richtung {name}"));
    list(json, "directions")?.iter().map(face).collect()
}

impl Decorator {
    pub fn parse_all(library: &mut Library<'_>, json: &Value, key: &str) -> Result<Vec<Self>> {
        list(json, key)?.iter().map(|decorator| Self::parse(library, decorator)).collect()
    }

    fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(match kind(json)? {
            "alter_ground" => Self::Ground(library.provider(json, "provider")?),
            "attached_to_leaves" => Self::Leaves {
                chance: float(json, "probability")?,
                apart: [int(json, "exclusion_radius_xz")?, int(json, "exclusion_radius_y")?],
                states: library.provider(json, "block_provider")?,
                room: int(json, "required_empty_blocks")?,
                faces: faces(json)?,
            },
            "attached_to_logs" => Self::Logs {
                chance: float(json, "probability")?,
                states: library.provider(json, "block_provider")?,
                faces: faces(json)?,
            },
            "beehive" => Self::Beehive(float(json, "probability")?),
            "cocoa" => Self::Cocoa(float(json, "probability")?),
            "creaking_heart" => Self::CreakingHeart(float(json, "probability")?, library.data.block_set("logs")),
            "leave_vine" => Self::LeafVines(float(json, "probability")?),
            "trunk_vine" => Self::TrunkVines,
            "pale_moss" => Self::PaleMoss(
                [
                    float(json, "leaves_probability")?,
                    float(json, "trunk_probability")?,
                    float(json, "ground_probability")?,
                ],
                library.feature(&Value::from("pale_moss_patch"))?,
            ),
            "place_on_ground" => Self::Litter {
                tries: int_or(json, "tries", 128),
                radius: int_or(json, "radius", 2),
                height: int_or(json, "height", 1),
                states: library.provider(json, "block_state_provider")?,
            },
            "shelf_mushroom" => Self::ShelfMushrooms(float(json, "probability")?),
            other => return Err(format!("Unbekannter Baumschmuck {other}")),
        })
    }

    pub fn place(&self, scene: &mut Scene<'_, '_>) {
        let (data, blocks) = (scene.region.tables.data, scene.region.tables.blocks);
        match self {
            Self::Ground(states) => {
                let feet = scene.feet();
                let lowest = feet.first().map(|p| p.y);
                for p in feet.into_iter().filter(|p| Some(p.y) == lowest) {
                    for (dx, dz) in [(-1, -1), (2, -1), (-1, 2), (2, 2)] {
                        scene.ground_circle(p.offset(dx, 0, dz), states);
                    }
                    for _ in 0..5 {
                        let place = scene.random.below(64);
                        let (x, z) = (place % 8, place / 8);
                        if x == 0 || x == 7 || z == 0 || z == 7 {
                            scene.ground_circle(p.offset(x - 3, 0, z - 3), states);
                        }
                    }
                }
            }
            Self::Leaves { chance, apart: [xz, y], states, room, faces } => {
                let mut taken = FxHashSet::default();
                for leaf in scene.shuffled(scene.leaves.clone()) {
                    let face = *scene.random.pick(faces);
                    let p = leaf.step(face);
                    if !taken.contains(&p)
                        && scene.random.f32() < *chance
                        && (1..=*room).all(|i| scene.region.is_air(leaf.steps(face, i)))
                    {
                        taken.extend(block_box(p.offset(-xz, -y, -xz), p.offset(*xz, *y, *xz)));
                        scene.put(p, states);
                    }
                }
            }
            Self::Logs { chance, states, faces } => {
                for log in scene.shuffled(scene.logs.clone()) {
                    let p = log.step(*scene.random.pick(faces));
                    if scene.random.f32() <= *chance && scene.region.is_air(p) {
                        scene.put(p, states);
                    }
                }
            }
            Self::Beehive(chance) => {
                if !scene.logs.is_empty() && scene.random.f32() < *chance {
                    scene.beehive();
                }
            }
            Self::Cocoa(chance) => {
                if scene.random.f32() >= *chance {
                    return;
                }
                let logs = scene.logs.clone();
                for log in logs.iter().filter(|log| log.y - logs[0].y <= 2) {
                    for face in HORIZONTAL {
                        if scene.random.f32() > 0.25 {
                            continue;
                        }
                        let p = log.step(opposite(face));
                        if scene.region.is_air(p) {
                            let age = ["0", "1", "2"][scene.random.below(3) as usize];
                            scene.set(p, data.with(data.with(blocks.cocoa, "age", age), "facing", FACES[face]));
                        }
                    }
                }
            }
            Self::CreakingHeart(chance, wood) => {
                if scene.logs.is_empty() || scene.random.f32() >= *chance {
                    return;
                }
                let logs = scene.shuffled(scene.logs.clone());
                let is_wood = |p: BlockPos| wood.contains(scene.region.tables.block(scene.region.get(p)));
                if let Some(p) = logs.into_iter().find(|log| ALL.iter().all(|face| is_wood(log.step(*face)))) {
                    let heart = data.with(blocks.creaking_heart, "creaking_heart_state", "dormant");
                    scene.set(p, data.with(heart, "natural", "true"));
                }
            }
            Self::LeafVines(chance) => {
                for leaf in scene.leaves.clone() {
                    for face in [WEST, EAST, NORTH, SOUTH] {
                        let mut p = leaf.step(face);
                        if scene.random.f32() >= *chance || !scene.region.is_air(p) {
                            continue;
                        }
                        scene.vine(p, opposite(face));
                        for _ in 0..4 {
                            p = p.step(DOWN);
                            if !scene.region.is_air(p) {
                                break;
                            }
                            scene.vine(p, opposite(face));
                        }
                    }
                }
            }
            Self::TrunkVines => {
                for log in scene.logs.clone() {
                    for face in [WEST, EAST, NORTH, SOUTH] {
                        if scene.random.below(3) > 0 && scene.region.is_air(log.step(face)) {
                            scene.vine(log.step(face), opposite(face));
                        }
                    }
                }
            }
            Self::PaleMoss([leaves, trunk, ground], patch) => {
                let shuffled = scene.shuffled(scene.logs.clone());
                let Some(lowest) = shuffled.into_iter().min_by_key(|p| p.y) else { return };
                if scene.random.f32() < *ground {
                    patch.place(scene.region, scene.random, lowest.step(UP));
                }
                for (list, chance) in [(scene.logs.clone(), trunk), (scene.leaves.clone(), leaves)] {
                    for p in list {
                        if scene.random.f32() < *chance && scene.region.is_air(p.step(DOWN)) {
                            scene.hang_moss(p.step(DOWN));
                        }
                    }
                }
            }
            Self::Litter { tries, radius, height, states } => {
                let feet = scene.feet();
                let Some(y) = feet.first().map(|p| p.y) else { return };
                let lowest = || feet.iter().filter(|p| p.y == y);
                let span = |of: fn(&BlockPos) -> i32| {
                    let [min, max] = [lowest().map(of).min(), lowest().map(of).max()].map(Option::unwrap_or_default);
                    [min - radius, max + radius]
                };
                let [[min_x, max_x], [min_z, max_z]] = [span(|p| p.x), span(|p| p.z)];
                for _ in 0..*tries {
                    let x = scene.random.between(min_x, max_x);
                    let y = scene.random.between(y - height, y + height);
                    let p = BlockPos::new(x, y, scene.random.between(min_z, max_z));
                    let above = p.step(UP);
                    if (scene.region.is_air(above) || scene.is_block(above, blocks.vine))
                        && scene.region.has(p, state_flags::FULL_OPAQUE)
                        && scene.region.height(NO_LEAVES, p.x, p.z) <= above.y
                    {
                        scene.put(above, states);
                    }
                }
            }
            Self::ShelfMushrooms(chance) => {
                if scene.random.f32() < *chance && !scene.logs.is_empty() {
                    scene.mushrooms();
                }
            }
        }
    }
}
