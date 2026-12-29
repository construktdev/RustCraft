//! Jigsaw structures: villages, outposts, trial chambers and others that are assembled from
//! templates with matching connectors.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, OnceLock};

use rc_protocol::BlockPos;
use rustc_hash::FxHashMap;
use serde_json::Value;

use super::cells::Bounds;
use super::feature::Library;
use super::placement::{Placed, height_map};
use super::proto::RAW_SURFACE;
use super::random::Random;
use super::shape::{DOWN, SOUTH, UP, opposite};
use super::structure::{Model, Part, Piece, Plan, Site, Works, raw_map};
use super::template::{Pose, Processor, Settings, Turn};
use super::values::{Heights, Weighted, field, flag, int, list, text};

type Result<T> = std::result::Result<T, String>;

/// Pieces stand one block deep in the ground.
const GROUND: i32 = 1;

/// Connector on a piece.
#[derive(Clone, Debug)]
pub struct Joint {
    pub p: BlockPos,
    pub front: usize,
    pub top: usize,
    /// The counterpart may be rotated arbitrarily.
    pub rollable: bool,
    /// Without a name the connector fits any other.
    pub name: Option<Arc<str>>,
    pub pool: Arc<str>,
    pub target: Arc<str>,
    pub placement: i32,
    pub selection: i32,
}

impl Joint {
    fn fits(&self, other: &Self) -> bool {
        self.front == opposite(other.front)
            && (self.rollable || self.top == other.top)
            && other.name.as_ref().is_none_or(|name| *name == self.target)
    }
}

enum Shape {
    Single {
        model: Model,
        /// Air in the template leaves what is there in place.
        legacy: bool,
        processors: Vec<Processor>,
    },
    List(Vec<Element>),
    Feature(Arc<Placed>),
    Empty,
}

struct Element {
    shape: Shape,
    /// Does not follow the terrain.
    rigid: bool,
}

/// Rules that apply to every piece.
struct Standard {
    markers: Processor,
    markers_and_air: Processor,
    joints: Processor,
    follow: Processor,
}

impl Element {
    fn parse<'a>(library: &mut Library<'a>, json: &'a Value) -> Result<Self> {
        let rigid = json["projection"].as_str() != Some("terrain_matching");
        let kind = rc_data::short(text(json, "element_type")?);
        let shape = match kind {
            "single_pool_element" | "legacy_single_pool_element" => Shape::Single {
                model: Model::new(library.data, text(json, "location")?),
                legacy: kind.starts_with("legacy"),
                processors: Processor::parse_all(library, field(json, "processors")?)?,
            },
            "list_pool_element" => {
                let parts = list(json, "elements")?.iter().map(|part| Self::parse(library, part));
                let mut parts: Vec<Self> = parts.collect::<Result<_>>()?;
                parts.iter_mut().for_each(|part| part.rigid = rigid);
                Shape::List(parts)
            }
            "feature_pool_element" => Shape::Feature(library.placed(field(json, "feature")?)?),
            "empty_pool_element" => Shape::Empty,
            other => return Err(format!("Unknown pool element {other}")),
        };
        Ok(Self { shape, rigid })
    }

    const fn is_empty(&self) -> bool {
        matches!(self.shape, Shape::Empty)
    }

    fn joints(&self, p: BlockPos, turn: Turn, random: &mut Random) -> Vec<Joint> {
        match &self.shape {
            Shape::Single { model, .. } => {
                let mut joints = model.get().joints(p, turn);
                random.shuffle(&mut joints);
                joints.sort_by_key(|joint| std::cmp::Reverse(joint.selection));
                joints
            }
            Shape::List(parts) => parts[0].joints(p, turn, random),
            Shape::Feature(_) => vec![Joint {
                p,
                front: DOWN,
                top: SOUTH,
                rollable: true,
                name: None,
                pool: "empty".into(),
                target: "empty".into(),
                placement: 0,
                selection: 0,
            }],
            Shape::Empty => Vec::new(),
        }
    }

    fn bounds(&self, p: BlockPos, turn: Turn) -> Bounds {
        match &self.shape {
            Shape::Single { model, .. } => model.get().bounds(p, &turn.into()),
            Shape::List(parts) => {
                let parts = parts.iter().filter(|part| !part.is_empty()).map(|part| part.bounds(p, turn));
                Bounds::around(parts.flat_map(|b| [b.min, b.max])).unwrap_or(Bounds { min: p, max: p })
            }
            Shape::Feature(_) | Shape::Empty => Bounds { min: p, max: p },
        }
    }

    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random, p: BlockPos, turn: Turn, site: &Assembly) -> bool {
        match &self.shape {
            Shape::Single { model, legacy, processors } => {
                let standard = &site.standard;
                let mut all: Vec<&Processor> = Vec::with_capacity(processors.len() + 3);
                if !legacy {
                    all.push(&standard.markers);
                }
                all.push(&standard.joints);
                all.extend(processors);
                if !self.rigid {
                    all.push(&standard.follow);
                }
                if *legacy {
                    all.push(&standard.markers_and_air);
                }
                let settings = Settings {
                    pose: Pose::from(turn),
                    clip: Some(works.clip),
                    processors: all,
                    floods: site.floods,
                    keeps_shape: true,
                    quiet: true,
                    ..Settings::default()
                };
                model.get().place(works.region, random, p, works.reference, &settings)
            }
            Shape::List(parts) => parts.iter().all(|part| part.place(works, random, p, turn, site)),
            Shape::Feature(placed) => placed.place(works.region, random, p),
            Shape::Empty => true,
        }
    }
}

pub struct Pool {
    /// Every piece as often as its weight
    elements: Vec<Arc<Element>>,
    fallback: Arc<str>,
    tallest: OnceLock<i32>,
}

impl Pool {
    fn shuffled(&self, random: &mut Random) -> Vec<Arc<Element>> {
        let mut elements = self.elements.clone();
        random.shuffle(&mut elements);
        elements
    }

    fn tallest(&self) -> i32 {
        *self.tallest.get_or_init(|| {
            let zero = BlockPos::new(0, 0, 0);
            let solid = self.elements.iter().filter(|element| !element.is_empty());
            solid.map(|element| element.bounds(zero, Turn::NONE).size()[1]).max().unwrap_or(0)
        })
    }
}

type Name = Arc<str>;

/// Pools that are only settled during planning.
enum Alias {
    Direct(Name, Name),
    Random(Name, Weighted<Name>),
    Group(Weighted<Vec<Alias>>),
}

impl Alias {
    fn parse(json: &Value) -> Result<Self> {
        let name = |json: &Value, key: &str| Ok::<_, String>(Name::from(rc_data::short(text(json, key)?)));
        Ok(match super::values::kind(json)? {
            "direct" => Self::Direct(name(json, "alias")?, name(json, "target")?),
            "random" => {
                let targets = Weighted::parse(list(json, "targets")?, |entry| target(entry).map(Name::from))?;
                Self::Random(name(json, "alias")?, targets)
            }
            "random_group" => Self::Group(Weighted::parse(list(json, "groups")?, |entry| {
                let entries = entry.as_array().or_else(|| entry["data"].as_array()).ok_or("Group expected")?;
                entries.iter().map(Self::parse).collect()
            })?),
            other => return Err(format!("Unknown alias {other}")),
        })
    }

    fn resolve(&self, random: &mut Random, out: &mut FxHashMap<Name, Name>) {
        match self {
            Self::Direct(from, to) => {
                out.insert(from.clone(), to.clone());
            }
            Self::Random(from, targets) => {
                if let Some(to) = targets.pick(random) {
                    out.insert(from.clone(), to.clone());
                }
            }
            Self::Group(groups) => {
                groups.pick(random).into_iter().flatten().for_each(|alias| alias.resolve(random, out));
            }
        }
    }
}

fn target(json: &Value) -> Result<&str> {
    let name = json.as_str().or_else(|| json["data"].as_str()).ok_or_else(|| format!("Name expected: {json}"))?;
    Ok(rc_data::short(name))
}

/// What all pieces of a jigsaw structure have in common.
struct Assembly {
    standard: Standard,
    floods: bool,
}

pub struct Jigsaw {
    pools: Pools,
    start: Name,
    anchor: Option<Box<str>>,
    depth: i32,
    height: Heights,
    /// Keeps space free for tall successors.
    expands: bool,
    map: Option<usize>,
    /// Greatest distance from the center, horizontal and vertical
    range: [i32; 2],
    padding: [i32; 2],
    aliases: Vec<Alias>,
    assembly: Arc<Assembly>,
}

impl Jigsaw {
    pub fn parse<'a>(library: &mut Library<'a>, json: &'a Value) -> Result<Self> {
        let data = library.data;
        let range = field(json, "max_distance_from_center")?;
        let range = match range.as_i64() {
            Some(both) => [both as i32; 2],
            None => [int(range, "horizontal")?, super::values::int_or(range, "vertical", 4064)],
        };
        let padding = &json["dimension_padding"];
        let padding = match padding.as_i64() {
            Some(both) => [both as i32; 2],
            None => ["bottom", "top"].map(|key| super::values::int_or(padding, key, 0)),
        };
        let aliases = json["pool_aliases"].as_array().map_or(&[][..], Vec::as_slice);
        let standard = Standard {
            markers: Processor::ignore(data, &["structure_block"]),
            markers_and_air: Processor::ignore(data, &["air", "structure_block"]),
            joints: Processor::Jigsaw,
            follow: Processor::Gravity(height_map("WORLD_SURFACE_WG")?, -1),
        };
        Ok(Self {
            pools: library.pools()?,
            start: rc_data::short(text(json, "start_pool")?).into(),
            anchor: json["start_jigsaw_name"].as_str().map(Into::into),
            depth: int(json, "size")?,
            height: Heights::parse(field(json, "start_height")?, library.tables.dim)?,
            expands: flag(json, "use_expansion_hack"),
            map: raw_map(json, "project_start_to_heightmap")?,
            range,
            padding,
            aliases: aliases.iter().map(Alias::parse).collect::<Result<_>>()?,
            assembly: Arc::new(Assembly {
                standard,
                floods: json["liquid_settings"].as_str() != Some("ignore_waterlogging"),
            }),
        })
    }
}

/// All pools of the game data, shared by all jigsaw structures.
pub type Pools = Arc<FxHashMap<Name, Pool>>;

pub fn load_pools(library: &mut Library<'_>) -> Result<Pools> {
    let mut pools = FxHashMap::default();
    let entries = library.rules.get("template_pool").ok_or("worldgen/template_pool is missing")?;
    for (name, json) in entries {
        let mut elements = Vec::new();
        for entry in list(json, "elements")? {
            let element = Element::parse(library, field(entry, "element")?).map_err(|e| format!("{name}: {e}"))?;
            let element = Arc::new(element);
            elements.extend((0..int(entry, "weight")?).map(|_| element.clone()));
        }
        let fallback = rc_data::short(text(json, "fallback")?).into();
        pools.insert(Name::from(&**name), Pool { elements, fallback, tallest: OnceLock::new() });
    }
    Ok(Arc::new(pools))
}

/// A placed piece while the structure is still growing.
struct Block {
    element: Arc<Element>,
    p: BlockPos,
    turn: Turn,
    bounds: Bounds,
    ground: i32,
    junctions: Vec<BlockPos>,
}

struct Member {
    element: Arc<Element>,
    p: BlockPos,
    turn: Turn,
    assembly: Arc<Assembly>,
}

impl Part for Member {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        self.element.place(works, random, self.p, self.turn, &self.assembly);
    }
}

/// Free space: a cuboid without those already assigned.
struct Space {
    outer: Bounds,
    taken: Vec<Bounds>,
}

impl Space {
    fn holds(&self, bounds: &Bounds) -> bool {
        self.outer.contains(bounds.min)
            && self.outer.contains(bounds.max)
            && !self.taken.iter().any(|taken| taken.meets(bounds))
    }
}

struct Builder<'a, 'b> {
    plan: &'a Jigsaw,
    site: &'a mut Site<'b>,
    names: FxHashMap<Name, Name>,
    blocks: Vec<Block>,
    spaces: Vec<Space>,
    /// Piece, its free space and its depth, ordered by priority
    queue: BTreeMap<i32, VecDeque<(usize, usize, i32)>>,
}

impl Builder<'_, '_> {
    fn pool(&self, name: &Name) -> Option<&Pool> {
        self.plan.pools.get(self.names.get(name).unwrap_or(name))
    }

    /// Searches for the next piece for every connector of a piece.
    fn extend(&mut self, index: usize, space: usize, depth: i32) {
        let Block { ref element, p, turn, bounds, ground, .. } = self.blocks[index];
        let rigid = element.rigid;
        let element = element.clone();
        let mut inside = None;
        for joint in element.joints(p, turn, &mut self.site.random) {
            let pools = self.plan.pools.clone();
            let name = self.names.get(&joint.pool).unwrap_or(&joint.pool);
            let Some(pool) = pools.get(name) else { continue };
            let Some(fallback) = pools.get(&pool.fallback) else { continue };
            let is_vacant = |pool: &Pool, name: &str| pool.elements.is_empty() && name != "empty";
            if is_vacant(pool, name) || is_vacant(fallback, &pool.fallback) {
                continue;
            }
            let beyond = joint.p.step(joint.front);
            let room = if bounds.contains(beyond) {
                *inside.get_or_insert_with(|| {
                    self.spaces.push(Space { outer: bounds, taken: Vec::new() });
                    self.spaces.len() - 1
                })
            } else {
                space
            };
            let mut candidates = Vec::new();
            if depth != self.plan.depth {
                candidates = pool.shuffled(&mut self.site.random);
            }
            candidates.extend(fallback.shuffled(&mut self.site.random));

            let Some((mut next, junction)) =
                self.attach(&joint, beyond, room, &candidates, bounds.min.y, rigid, ground)
            else {
                continue;
            };
            self.blocks[index].junctions.push(junction);
            self.spaces[room].taken.push(next.bounds);
            next.junctions.reserve(2);
            self.blocks.push(next);
            if depth < self.plan.depth {
                self.queue.entry(joint.placement).or_default().push_back((self.blocks.len() - 1, room, depth + 1));
            }
        }
    }

    /// Height the piece should keep free because of its tallest successors.
    fn needed(&self, joints: &[Joint], bounds: &Bounds) -> i32 {
        if !self.plan.expands || bounds.size()[1] > 16 {
            return 0;
        }
        let inner = joints.iter().filter(|joint| bounds.contains(joint.p.step(joint.front)));
        let height = inner.map(|joint| {
            let pool = self.pool(&joint.pool);
            let fallback = pool.and_then(|pool| self.plan.pools.get(&pool.fallback));
            pool.map_or(0, Pool::tallest).max(fallback.map_or(0, Pool::tallest))
        });
        height.max().unwrap_or(0)
    }

    fn attach(
        &mut self,
        source: &Joint,
        beyond: BlockPos,
        room: usize,
        candidates: &[Arc<Element>],
        base: i32,
        rigid: bool,
        ground: i32,
    ) -> Option<(Block, BlockPos)> {
        let height = source.p.y - base;
        let mut surface = None;
        for element in candidates {
            if element.is_empty() {
                return None;
            }
            let mut turns = Turn::ALL;
            self.site.random.shuffle(&mut turns);
            for turn in turns {
                let zero = BlockPos::new(0, 0, 0);
                let joints = element.joints(zero, turn, &mut self.site.random);
                let needed = self.needed(&joints, &element.bounds(zero, turn));
                for joint in joints.iter().filter(|joint| source.fits(joint)) {
                    let raw = beyond.offset(-joint.p.x, -joint.p.y, -joint.p.z);
                    let bounds = element.bounds(raw, turn);
                    let step = i32::from(source.front == UP) - i32::from(source.front == DOWN);
                    let rise = height - joint.p.y + step;
                    let (world, map) = (self.site.world, RAW_SURFACE);
                    let mut surface = || *surface.get_or_insert_with(|| world.floor(map, source.p.x, source.p.z));
                    let y = if rigid && element.rigid { base + rise } else { surface() - joint.p.y };
                    let up = y - bounds.min.y;
                    let mut bounds = Bounds { min: bounds.min.offset(0, up, 0), max: bounds.max.offset(0, up, 0) };
                    if needed > 0 {
                        let tall = (needed + 1).max(bounds.max.y - bounds.min.y);
                        bounds.max.y = bounds.max.y.max(bounds.min.y + tall);
                    }
                    if !self.spaces[room].holds(&bounds) {
                        continue;
                    }
                    let own = if element.rigid { ground - rise } else { GROUND };
                    let level = if rigid {
                        base + height
                    } else if element.rigid {
                        y + joint.p.y
                    } else {
                        surface() + rise / 2
                    };
                    let next = Block {
                        element: element.clone(),
                        p: raw.offset(0, up, 0),
                        turn,
                        bounds,
                        ground: own,
                        junctions: vec![BlockPos::new(source.p.x, level - joint.p.y + own, source.p.z)],
                    };
                    return Some((next, BlockPos::new(beyond.x, level - height + ground, beyond.z)));
                }
            }
        }
        None
    }
}

impl Plan for Jigsaw {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        let height = self.height.get(&mut site.random);
        let origin = site.corner(height);
        let mut names = FxHashMap::default();
        if !self.aliases.is_empty() {
            let mut random = Random::linear(site.world.seed).positional().at(origin.x, origin.y, origin.z);
            self.aliases.iter().for_each(|alias| alias.resolve(&mut random, &mut names));
        }
        let turn = *site.random.pick(&Turn::ALL);
        let start = names.get(&self.start).unwrap_or(&self.start);
        let Some(pool) = self.pools.get(start).filter(|pool| !pool.elements.is_empty()) else { return Vec::new() };
        let element = site.random.pick(&pool.elements).clone();
        if element.is_empty() {
            return Vec::new();
        }
        let mut anchor = BlockPos::new(0, 0, 0);
        if let Some(name) = &self.anchor {
            let joints = element.joints(origin, turn, &mut site.random);
            let found = joints.iter().find(|j| j.name.as_deref() == Some(rc_data::short(name)));
            let Some(found) = found else { return Vec::new() };
            anchor = found.p.offset(-origin.x, -origin.y, -origin.z);
        }
        let p = origin.offset(-anchor.x, -anchor.y, -anchor.z);
        let bounds = element.bounds(p, turn);
        let (x, z) = ((bounds.min.x + bounds.max.x) / 2, (bounds.min.z + bounds.max.z) / 2);
        let bottom = self.map.map_or(p.y, |map| height + site.world.floor(map, x, z));
        let up = bottom - (bounds.min.y + GROUND);
        let bounds = Bounds { min: bounds.min.offset(0, up, 0), max: bounds.max.offset(0, up, 0) };
        let [below, above] = self.padding;
        let dim = site.world.tables.dim;
        let (lowest, highest) = (dim.min_y(), dim.max_y() - 1);
        if self.padding != [0, 0] && (bounds.min.y < lowest + below || bounds.max.y > highest - above) {
            return Vec::new();
        }
        let y = bottom + anchor.y;
        if !site.suits(BlockPos::new(x, y, z)) {
            return Vec::new();
        }

        let [wide, high] = self.range;
        let outer = Bounds {
            min: BlockPos::new(x - wide, (y - high).max(lowest + below), z - wide),
            max: BlockPos::new(x + wide, (y + high).min(highest - above), z + wide),
        };
        let first = Block { element, p: p.offset(0, up, 0), turn, bounds, ground: GROUND, junctions: Vec::new() };
        let mut builder = Builder {
            plan: self,
            site,
            names,
            blocks: vec![first],
            spaces: vec![Space { outer, taken: vec![bounds] }],
            queue: BTreeMap::new(),
        };
        if self.depth > 0 {
            builder.extend(0, 0, 0);
            while let Some(mut entry) = builder.queue.last_entry() {
                let next = entry.get_mut().pop_front();
                if entry.get().is_empty() {
                    entry.remove();
                }
                if let Some((index, space, depth)) = next {
                    builder.extend(index, space, depth);
                }
            }
        }
        let piece = |block: Block| Piece {
            bounds: block.bounds,
            ground: block.element.rigid.then_some(block.ground),
            junctions: block.junctions,
            part: Box::new(Member {
                element: block.element,
                p: block.p,
                turn: block.turn,
                assembly: self.assembly.clone(),
            }),
        };
        builder.blocks.into_iter().map(piece).collect()
    }
}
