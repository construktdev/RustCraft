//! Templates: stored pieces that come into the world rotated, weathered and flooded.

use std::io::Read;
use std::sync::Arc;

use flate2::read::GzDecoder;
use rc_data::{BlockSet, GameData, state_flags};
use rc_protocol::{BlockPos, Compound, Nbt, buf::Reader};
use serde_json::Value;

use super::block_state;
use super::cells::Bounds;
use super::feature::{Feature, Library};
use super::jigsaw::Joint;
use super::placement::height_map;
use super::predicate::block_set;
use super::random::{Random, position_seed};
use super::region::Region;
use super::shape::{AXES, DOWN, EAST, FACES, Filled, HORIZONTAL, NORTH, SOUTH, UP, WEST, face_of};
use super::tables::Tables;
pub use super::turn::{Pose, Turn};
use super::values::{Ints, Weighted, field, float, int, list, text};

type Result<T> = std::result::Result<T, String>;

#[derive(Clone)]
pub struct Block {
    /// In the template relative to its corner, when placing the position in the world
    pub p: BlockPos,
    pub state: u16,
    pub nbt: Option<Arc<Compound>>,
}

/// Block of a template at rest. Loaded templates stay in memory, so it takes only eight bytes.
#[derive(Clone, Copy)]
struct Brick {
    p: [i16; 3],
    state: u16,
}

/// Creature or item that comes with the template.
struct Guest {
    pos: [f64; 3],
    cell: BlockPos,
    nbt: Compound,
}

pub struct Template {
    pub size: [i32; 3],
    /// Versions of the same piece, such as ships made of different wood
    versions: Vec<Box<[Brick]>>,
    /// The few blocks with content: number of the block, ascending, the same in all versions
    contents: Box<[(u32, Arc<Compound>)]>,
    /// The connectors per version
    joints: Vec<Vec<Joint>>,
    guests: Vec<Guest>,
}

fn read_joint(data: &GameData, block: &Block) -> Option<Joint> {
    let (front, top) = data.prop(block.state, "orientation")?.split_once('_')?;
    let (front, top) = (face_of(front)?, face_of(top)?);
    let nbt = block.nbt.as_ref()?;
    let name = |key: &str| Arc::from(rc_data::short(nbt.string(key).unwrap_or("empty")));
    let rollable = nbt.string("joint").map_or(front == UP || front == DOWN, |joint| joint == "rollable");
    Some(Joint {
        p: block.p,
        front,
        top,
        rollable,
        name: Some(name("name")),
        pool: name("pool"),
        target: name("target"),
        placement: nbt.int("placement_priority").unwrap_or(0) as i32,
        selection: nbt.int("selection_priority").unwrap_or(0) as i32,
    })
}

fn triple(nbt: Option<&[Nbt]>) -> [i32; 3] {
    std::array::from_fn(|i| nbt.and_then(|list| list.get(i)).and_then(Nbt::as_i64).unwrap_or_default() as i32)
}

fn cell(nbt: Option<&[Nbt]>) -> BlockPos {
    let [x, y, z] = triple(nbt);
    BlockPos::new(x, y, z)
}

fn read_state(data: &GameData, nbt: &Compound) -> u16 {
    let state = nbt.string("id").and_then(|name| data.parse_state(name)).unwrap_or(data.known.air);
    let props = nbt.compound("properties").into_iter().flat_map(|props| &props.0);
    props.fold(state, |state, (key, value)| data.with(state, key, value.as_str().unwrap_or_default()))
}

impl Template {
    pub fn load(data: &GameData, name: &str) -> Result<Self> {
        let packed = data.worldgen.templates.get(name).ok_or_else(|| format!("The template {name} is missing"))?;
        let mut raw = Vec::new();
        GzDecoder::new(&packed.0[..]).read_to_end(&mut raw).map_err(|e| format!("{name}: {e}"))?;
        let nbt = Nbt::read_named(&mut Reader::new(&raw)).map_err(|e| format!("{name}: {e}"))?;
        let root = nbt.as_compound().ok_or_else(|| format!("{name}: no valid content"))?;

        let palette = |list: &[Nbt]| -> Vec<u16> {
            list.iter().filter_map(Nbt::as_compound).map(|entry| read_state(data, entry)).collect()
        };
        let palettes: Vec<Vec<u16>> = match root.list("palettes") {
            Some(list) => {
                list.iter().map(|entry| if let Nbt::List(list) = entry { palette(list) } else { Vec::new() }).collect()
            }
            None => vec![palette(root.list("palette").unwrap_or_default())],
        };
        let blocks = || root.list("blocks").unwrap_or_default().iter().filter_map(Nbt::as_compound);
        let versions = palettes.iter().map(|palette| {
            let brick = |block: &Compound| {
                let state = palette.get(block.int("state").unwrap_or_default() as usize);
                Brick {
                    p: triple(block.list("pos")).map(|v| v as i16),
                    state: state.copied().unwrap_or(data.known.air),
                }
            };
            blocks().map(brick).collect()
        });
        let versions = versions.collect();
        let content = |(i, block): (u32, &Compound)| Some((i, Arc::new(block.compound("nbt")?.clone())));
        let contents = (0..).zip(blocks()).filter_map(content).collect();
        let guests =
            root.list("entities").unwrap_or_default().iter().filter_map(Nbt::as_compound).filter_map(|guest| {
                let pos = guest.list("pos")?;
                Some(Guest {
                    pos: std::array::from_fn(|i| pos.get(i).and_then(Nbt::as_f64).unwrap_or_default()),
                    cell: cell(guest.list("blockPos")),
                    nbt: guest.compound("nbt")?.clone(),
                })
            });
        let mut template =
            Self { size: triple(root.list("size")), versions, contents, joints: Vec::new(), guests: guests.collect() };
        let jigsaw = data.block_id("jigsaw");
        let joints = template.versions.iter().map(|bricks| {
            let own = template.blocks(bricks).filter(|b| Some(data.block_of[usize::from(b.state)]) == jigsaw);
            own.filter_map(|block| read_joint(data, &block)).collect()
        });
        template.joints = joints.collect();
        Ok(template)
    }

    pub fn empty() -> Self {
        Self { size: [0; 3], versions: Vec::new(), contents: Box::default(), joints: Vec::new(), guests: Vec::new() }
    }

    /// Connectors of the template when it stands rotated at `p`.
    pub fn joints(&self, p: BlockPos, turn: Turn) -> Vec<Joint> {
        let Some(version) = self.joints.get(own_random(p).below(self.joints.len().max(1) as i32) as usize) else {
            return Vec::new();
        };
        let pose = Pose::from(turn);
        let joint = |joint: &Joint| {
            let by = pose.apply(joint.p);
            Joint {
                p: p.offset(by.x, by.y, by.z),
                front: turn.face(joint.front),
                top: turn.face(joint.top),
                ..joint.clone()
            }
        };
        version.iter().map(joint).collect()
    }

    /// Named markers and where they lie in the world.
    pub fn markers(&self, p: BlockPos, pose: &Pose) -> Vec<(String, BlockPos)> {
        if self.versions.is_empty() {
            return Vec::new();
        }
        let marker = |block: Block| {
            let nbt = block.nbt.as_ref().filter(|nbt| nbt.string("mode") == Some("DATA"))?;
            let by = pose.apply(block.p);
            Some((nbt.string("metadata")?.to_owned(), p.offset(by.x, by.y, by.z)))
        };
        self.version(&mut own_random(p)).filter_map(marker).collect()
    }

    /// What takes the place of the connectors when the template stands at `p`.
    pub fn plugs(&self, data: &GameData, p: BlockPos, pose: &Pose) -> Vec<(BlockPos, u16)> {
        if self.versions.is_empty() || self.joints.iter().all(Vec::is_empty) {
            return Vec::new();
        }
        let jigsaw = data.block_id("jigsaw");
        let plug = |block: Block| {
            let nbt = block.nbt.as_ref().filter(|_| Some(data.block_of[usize::from(block.state)]) == jigsaw)?;
            let by = pose.apply(block.p);
            let state = data.parse_state(nbt.string("final_state").unwrap_or("air")).unwrap_or(0);
            Some((p.offset(by.x, by.y, by.z), state))
        };
        self.version(&mut own_random(p)).filter_map(plug).collect()
    }

    /// Occupied space when the template stands at `p`.
    pub fn bounds(&self, p: BlockPos, pose: &Pose) -> Bounds {
        let [x, y, z] = self.size;
        let a = pose.apply(BlockPos::new(0, 0, 0));
        let b = pose.apply(BlockPos::new(x - 1, y - 1, z - 1));
        Bounds {
            min: p.offset(a.x.min(b.x), a.y.min(b.y), a.z.min(b.z)),
            max: p.offset(a.x.max(b.x), a.y.max(b.y), a.z.max(b.z)),
        }
    }

    /// The version chosen at this position.
    fn version<'a>(&'a self, random: &mut Random) -> impl ExactSizeIterator<Item = Block> + use<'a> {
        self.blocks(&self.versions[random.below(self.versions.len() as i32) as usize])
    }

    /// The blocks of a version together with their content.
    fn blocks(&self, bricks: &[Brick]) -> impl ExactSizeIterator<Item = Block> {
        let mut contents = self.contents.iter().peekable();
        bricks.iter().enumerate().map(move |(i, Brick { p: [x, y, z], state })| Block {
            p: BlockPos::new((*x).into(), (*y).into(), (*z).into()),
            state: *state,
            nbt: contents.next_if(|(at, _)| *at as usize == i).map(|(_, nbt)| nbt.clone()),
        })
    }

    /// Places the template at `p`. Ranges in the rules measure their distance from `reference`.
    pub fn place(
        &self,
        region: &mut Region<'_>,
        random: &mut Random,
        p: BlockPos,
        reference: BlockPos,
        settings: &Settings<'_>,
    ) -> bool {
        if self.versions.is_empty() {
            return false;
        }
        let version = if settings.shares_random { self.version(random) } else { self.version(&mut own_random(p)) };
        if version.len() == 0 && (!settings.guests || self.guests.is_empty()) || self.size.iter().any(|s| *s < 1) {
            return false;
        }
        let site = Site { p, reference, settings };
        let blocks = site.process(region, random, version);
        let mut placed: Vec<BlockPos> = Vec::with_capacity(blocks.len());
        let (mut thirsty, mut sources) = (Vec::new(), Vec::new());
        for block in blocks {
            let p = block.p;
            if !settings.reaches(p) {
                continue;
            }
            let tables = region.tables;
            let before = region.get(p);
            let state = tables.turns.flipped(block.state, settings.pose.flip);
            let state = tables.turns.turned(state, settings.pose.turn);
            if !settings.set(region, p, state) {
                continue;
            }
            placed.push(p);
            if let Some(nbt) = &block.nbt {
                region.furnish_block(p, state, nbt, random);
            }
            if settings.floods {
                if tables.data.has(state, state_flags::FLUID_SOURCE) {
                    sources.push(p);
                } else if tables.data.prop(state, "waterlogged").is_some() {
                    let source = tables.data.has(before, state_flags::FLUID_SOURCE);
                    if tables.is_water_source(before) {
                        flood(region, p, state);
                    }
                    if !source {
                        thirsty.push(p);
                    }
                }
            }
        }
        // Water flows from the surroundings into everything that can hold it.
        loop {
            let before = thirsty.len();
            thirsty.retain(|p| {
                let near = [UP, NORTH, EAST, SOUTH, WEST].into_iter().map(|face| p.step(face));
                let source = std::iter::once(*p)
                    .chain(near.filter(|near| !sources.contains(near)))
                    .map(|near| region.get(near))
                    .find(|state| region.tables.data.has(*state, state_flags::FLUID_SOURCE));
                let Some(source) = source else { return true };
                if region.tables.is_water_source(source) {
                    flood(region, *p, region.get(*p));
                }
                false
            });
            if thirsty.len() == before || thirsty.is_empty() {
                break;
            }
        }
        if !settings.keeps_shape && !placed.is_empty() {
            if let Some(bounds) = Bounds::around(placed.iter().copied()) {
                let mut filled = Filled::new(bounds);
                placed.iter().for_each(|p| filled.insert(*p));
                region.settle_edges(bounds, &filled);
            }
            for p in placed {
                let state = region.get(p);
                let settled = region.settle(state, p);
                if settled != state {
                    region.set_quietly(p, settled);
                }
            }
        }
        if settings.guests {
            for guest in &self.guests {
                let cell = settings.pose.apply(guest.cell);
                if settings.reaches(p.offset(cell.x, cell.y, cell.z)) {
                    let [x, y, z] = settings.pose.apply_point(guest.pos);
                    let pos = [x + f64::from(p.x), y + f64::from(p.y), z + f64::from(p.z)];
                    region.invite(settings.pose.turned(&guest.nbt, pos), pos);
                }
            }
        }
        true
    }
}

/// Lets water into a block that can hold it. Fire and candles go out in the process.
fn flood(region: &mut Region<'_>, p: BlockPos, state: u16) {
    let data = region.tables.data;
    if data.prop(state, "waterlogged") == Some("false") && data.prop(state, "type") != Some("double") {
        region.set(p, data.with(data.with(state, "waterlogged", "true"), "lit", "false"));
        region.flow(p);
    }
}

const fn own_random(p: BlockPos) -> Random {
    Random::linear(position_seed(p.x, p.y, p.z))
}

/// How a template comes into the world.
pub struct Settings<'a> {
    pub pose: Pose,
    /// Only this area may be changed.
    pub clip: Option<Bounds>,
    pub processors: Vec<&'a Processor>,
    /// Water at the position fills blocks that can hold it.
    pub floods: bool,
    /// Blocks stay exactly as they are in the template.
    pub keeps_shape: bool,
    pub guests: bool,
    /// Weathering draws from the given random source instead of from one per position.
    pub shares_random: bool,
    /// Places blocks without noting them for postprocessing.
    pub quiet: bool,
}

impl Default for Settings<'_> {
    fn default() -> Self {
        Self {
            pose: Pose::default(),
            clip: None,
            processors: Vec::new(),
            floods: true,
            keeps_shape: false,
            guests: true,
            shares_random: false,
            quiet: false,
        }
    }
}

impl Settings<'_> {
    fn reaches(&self, p: BlockPos) -> bool {
        self.clip.is_none_or(|clip| clip.contains(p))
    }

    fn set(&self, region: &mut Region<'_>, p: BlockPos, state: u16) -> bool {
        if self.quiet { region.set_quietly(p, state) } else { region.set(p, state) }
    }
}

struct Site<'a, 's> {
    p: BlockPos,
    reference: BlockPos,
    settings: &'a Settings<'s>,
}

impl Site<'_, '_> {
    /// Converts the blocks to world positions and runs them through all rules.
    fn process(
        &self,
        region: &Region<'_>,
        random: &mut Random,
        blocks: impl ExactSizeIterator<Item = Block>,
    ) -> Vec<Block> {
        let whole = self.settings.processors.iter().any(|p| matches!(p, Processor::Capped(..)));
        let mut out = Vec::with_capacity(blocks.len());
        let mut heights = Vec::with_capacity(blocks.len());
        for block in blocks {
            let by = self.settings.pose.apply(block.p);
            let p = self.p.offset(by.x, by.y, by.z);
            if !whole && !self.settings.reaches(p) {
                continue;
            }
            let y = block.p.y;
            let mut result = Some(Block { p, ..block });
            for processor in &self.settings.processors {
                let Some(block_now) = result else { break };
                result = self.apply(processor, region, random, y, block_now);
            }
            if let Some(result) = result {
                out.push(result);
                heights.push(y);
            }
        }
        for processor in &self.settings.processors {
            if let Processor::Capped(inner, limit) = processor {
                self.cap(inner, limit, region, random, &heights, &mut out);
            }
        }
        out
    }

    /// Applies a rule to only a few, randomly chosen blocks.
    fn cap(
        &self,
        inner: &Processor,
        limit: &Ints,
        region: &Region<'_>,
        random: &mut Random,
        heights: &[i32],
        blocks: &mut [Block],
    ) {
        if limit.max() == 0 || blocks.is_empty() {
            return;
        }
        let mut choice = Random::linear(region.seed).positional().at(self.p.x, self.p.y, self.p.z);
        let most = limit.get(&mut choice).min(blocks.len() as i32);
        if most < 1 {
            return;
        }
        let mut order: Vec<usize> = (0..blocks.len()).collect();
        choice.shuffle(&mut order);
        let mut changed = 0;
        for i in order {
            if changed >= most {
                break;
            }
            let old = &blocks[i];
            let Some(new) = self.apply(inner, region, random, heights[i], old.clone()) else { continue };
            if new.state != old.state || new.p != old.p || new.nbt != old.nbt {
                blocks[i] = new;
                changed += 1;
            }
        }
    }

    fn apply(
        &self,
        processor: &Processor,
        region: &Region<'_>,
        random: &mut Random,
        height: i32,
        block: Block,
    ) -> Option<Block> {
        let (data, tables, p) = (region.tables.data, region.tables, block.p);
        let kept = |state: Option<u16>, block: Block| Some(Block { state: state.unwrap_or(block.state), ..block });
        let mut own;
        let random = if self.settings.shares_random {
            random
        } else {
            own = own_random(p);
            &mut own
        };
        match processor {
            Processor::Rules(rules) => {
                let mut random = own_random(p);
                let Some(rule) = rules.iter().find(|rule| rule.applies(region, &mut random, &block, self.reference))
                else {
                    return Some(block);
                };
                let nbt = rule.output(&mut random, block.nbt);
                Some(Block { p, state: rule.state, nbt })
            }
            Processor::Rot(blocks, integrity) => {
                let affected = blocks.as_ref().is_none_or(|blocks| blocks.contains(tables.block(block.state)));
                (!affected || random.f32() <= *integrity).then_some(block)
            }
            Processor::Age(ruins, mossiness) => kept(ruins.age(data, random, *mossiness, block.state), block),
            Processor::Ignore(blocks) => (!blocks.contains(tables.block(block.state))).then_some(block),
            Processor::Blackstone(pairs) => {
                let own = tables.block(block.state);
                let state = pairs.iter().find(|(from, _)| *from == own).map(|(_, to)| {
                    ["facing", "half", "type"].iter().fold(*to, |state, prop| {
                        data.prop(block.state, prop).map_or(state, |value| data.with(state, prop, value))
                    })
                });
                kept(state, block)
            }
            // Only takes effect once all blocks are settled.
            Processor::Capped(..) => Some(block),
            Processor::Gravity(map, offset) => {
                let y = region.height(*map, p.x, p.z) + offset + height;
                Some(Block { p: BlockPos::new(p.x, y, p.z), ..block })
            }
            Processor::Jigsaw => {
                if !tables.is(block.state, tables.blocks.jigsaw) {
                    return Some(block);
                }
                let Some(nbt) = &block.nbt else { return Some(block) };
                let state = data.parse_state(nbt.string("final_state").unwrap_or("minecraft:air"))?;
                (!tables.is(state, tables.blocks.structure_void)).then_some(Block { p, state, nbt: None })
            }
            Processor::Lava => {
                let sunk = tables.is(region.get(p), tables.blocks.lava) && !data.is_full_cube(block.state);
                kept(sunk.then_some(tables.blocks.lava), block)
            }
            Processor::Protected(blocks) => (!blocks.contains(tables.block(region.get(p)))).then_some(block),
        }
    }
}

/// Change to the blocks of a template.
pub enum Processor {
    Rules(Vec<Rule>),
    /// Drops blocks, all or only certain ones.
    Rot(Option<BlockSet>, f32),
    /// Weathered masonry with a share of moss
    Age(Box<Ruins>, f32),
    Ignore(BlockSet),
    Blackstone(Vec<(u16, u16)>),
    Capped(Box<Processor>, Ints),
    /// Follows the surface.
    Gravity(usize, i32),
    /// Replaces jigsaw blocks with what should be in their place.
    Jigsaw,
    Lava,
    /// Existing blocks that are not replaced
    Protected(BlockSet),
}

impl Processor {
    pub fn parse_all(library: &Library<'_>, json: &Value) -> Result<Vec<Self>> {
        let json = match json.as_str() {
            Some("empty" | "minecraft:empty") => return Ok(Vec::new()),
            Some(name) => library.entry("processor_list", name)?,
            None => json,
        };
        let entries = json.as_array().map_or_else(|| list(json, "processors"), |list| Ok(list))?;
        entries.iter().map(|entry| Self::parse(library.data, entry)).collect()
    }

    pub fn parse(data: &GameData, json: &Value) -> Result<Self> {
        Ok(match rc_data::short(text(json, "processor_type")?) {
            "rule" => {
                Self::Rules(list(json, "rules")?.iter().map(|rule| Rule::parse(data, rule)).collect::<Result<_>>()?)
            }
            "block_rot" => {
                let blocks = json.get("rottable_blocks").map(|blocks| block_set(data, blocks)).transpose()?;
                Self::Rot(blocks, float(json, "integrity")?)
            }
            "block_age" => Self::age(data, float(json, "mossiness")?)?,
            "block_ignore" => {
                let mut blocks = BlockSet::default();
                for block in list(json, "blocks")? {
                    blocks.insert(data.block_of[usize::from(block_state(data, block)?)]);
                }
                Self::Ignore(blocks)
            }
            "blackstone_replace" => Self::blackstone(data)?,
            "capped" => {
                let inner = Self::parse(data, field(json, "delegate")?)?;
                Self::Capped(Box::new(inner), Ints::parse(field(json, "limit")?)?)
            }
            "gravity" => Self::Gravity(height_map(text(json, "heightmap")?)?, int(json, "offset")?),
            "jigsaw_replacement" => Self::Jigsaw,
            "lava_submerged_block" => Self::Lava,
            "protected_blocks" => Self::Protected(block_set(data, field(json, "value")?)?),
            other => return Err(format!("Unknown processor {other}")),
        })
    }

    pub fn ignore(data: &GameData, names: &[&str]) -> Self {
        let mut blocks = BlockSet::default();
        names.iter().filter_map(|name| data.block_id(name)).for_each(|block| blocks.insert(block));
        Self::Ignore(blocks)
    }

    pub fn age(data: &GameData, mossiness: f32) -> Result<Self> {
        Ok(Self::Age(Box::new(Ruins::new(data)?), mossiness))
    }

    /// Replaces masonry with its blackstone counterpart.
    pub fn blackstone(data: &GameData) -> Result<Self> {
        const PAIRS: [(&str, &str); 23] = [
            ("cobblestone", "blackstone"),
            ("mossy_cobblestone", "blackstone"),
            ("stone", "polished_blackstone"),
            ("stone_bricks", "polished_blackstone_bricks"),
            ("mossy_stone_bricks", "polished_blackstone_bricks"),
            ("cobblestone_stairs", "blackstone_stairs"),
            ("mossy_cobblestone_stairs", "blackstone_stairs"),
            ("stone_stairs", "polished_blackstone_stairs"),
            ("stone_brick_stairs", "polished_blackstone_brick_stairs"),
            ("mossy_stone_brick_stairs", "polished_blackstone_brick_stairs"),
            ("cobblestone_slab", "blackstone_slab"),
            ("mossy_cobblestone_slab", "blackstone_slab"),
            ("smooth_stone_slab", "polished_blackstone_slab"),
            ("stone_slab", "polished_blackstone_slab"),
            ("stone_brick_slab", "polished_blackstone_brick_slab"),
            ("mossy_stone_brick_slab", "polished_blackstone_brick_slab"),
            ("stone_brick_wall", "polished_blackstone_brick_wall"),
            ("mossy_stone_brick_wall", "polished_blackstone_brick_wall"),
            ("cobblestone_wall", "blackstone_wall"),
            ("mossy_cobblestone_wall", "blackstone_wall"),
            ("chiseled_stone_bricks", "chiseled_polished_blackstone"),
            ("cracked_stone_bricks", "cracked_polished_blackstone_bricks"),
            ("iron_bars", "iron_chain"),
        ];
        let pairs = PAIRS.iter().map(|(from, to)| {
            let from = data.block_id(from).ok_or_else(|| format!("Unknown block {from}"))?;
            Ok((from, data.parse_state(to).ok_or_else(|| format!("Unknown block {to}"))?))
        });
        pairs.collect::<Result<_>>().map(Self::Blackstone)
    }
}

/// Blocks that masonry weathers into.
pub struct Ruins {
    solid: BlockSet,
    stairs: BlockSet,
    slabs: BlockSet,
    walls: BlockSet,
    obsidian: BlockSet,
    cracked: u16,
    mossy: u16,
    brick_stairs: u16,
    mossy_stairs: u16,
    mossy_slab: u16,
    mossy_wall: u16,
    plain_slabs: [u16; 2],
    crying: u16,
}

impl Ruins {
    fn new(data: &GameData) -> Result<Self> {
        let state = |name: &str| data.parse_state(name).ok_or_else(|| format!("Unknown block {name}"));
        let blocks = |names: &[&str]| {
            let mut set = BlockSet::default();
            names.iter().filter_map(|name| data.block_id(name)).for_each(|block| set.insert(block));
            set
        };
        Ok(Self {
            solid: blocks(&["stone_bricks", "stone", "chiseled_stone_bricks"]),
            stairs: data.block_set("stairs"),
            slabs: data.block_set("slabs"),
            walls: data.block_set("walls"),
            obsidian: blocks(&["obsidian"]),
            cracked: state("cracked_stone_bricks")?,
            mossy: state("mossy_stone_bricks")?,
            brick_stairs: state("stone_brick_stairs")?,
            mossy_stairs: state("mossy_stone_brick_stairs")?,
            mossy_slab: state("mossy_stone_brick_slab")?,
            mossy_wall: state("mossy_stone_brick_wall")?,
            plain_slabs: [state("stone_slab")?, state("stone_brick_slab")?],
            crying: state("crying_obsidian")?,
        })
    }

    fn age(&self, data: &GameData, random: &mut Random, mossiness: f32, state: u16) -> Option<u16> {
        let block = data.block_of[usize::from(state)];
        if self.solid.contains(block) {
            if random.f32() >= 0.5 {
                return None;
            }
            // Both stairs are rolled, even if neither wins in the end.
            let [plain, mossy] = [self.brick_stairs, self.mossy_stairs].map(|stairs| {
                let facing = FACES[*random.pick(&HORIZONTAL)];
                data.with(data.with(stairs, "facing", facing), "half", random.pick(&["top", "bottom"]))
            });
            let options = if random.f32() < mossiness { [self.mossy, mossy] } else { [self.cracked, plain] };
            Some(*random.pick(&options))
        } else if self.stairs.contains(block) {
            if random.f32() >= 0.5 {
                return None;
            }
            let mossy = [data.copy_props(state, self.mossy_stairs), self.mossy_slab];
            let options = if random.f32() < mossiness { mossy } else { self.plain_slabs };
            Some(*random.pick(&options))
        } else if self.slabs.contains(block) {
            (random.f32() < mossiness).then(|| data.copy_props(state, self.mossy_slab))
        } else if self.walls.contains(block) {
            (random.f32() < mossiness).then(|| data.copy_props(state, self.mossy_wall))
        } else if self.obsidian.contains(block) {
            (random.f32() < 0.15).then_some(self.crying)
        } else {
            None
        }
    }
}

/// Replaces a block if it itself, its position and what exists there match.
pub struct Rule {
    input: Match,
    place: Match,
    range: Option<Range>,
    state: u16,
    /// Loot table the new block receives
    loot: Option<Box<str>>,
}

impl Rule {
    fn parse(data: &GameData, json: &Value) -> Result<Self> {
        let modifier = json.get("block_entity_modifier");
        let loot = match modifier.map(|m| text(m, "type").map(rc_data::short)).transpose()? {
            None | Some("passthrough") => None,
            Some("append_loot") => Some(text(field(json, "block_entity_modifier")?, "loot_table")?.into()),
            Some(other) => return Err(format!("Unknown modifier {other}")),
        };
        Ok(Self {
            input: Match::parse(data, field(json, "input_predicate")?)?,
            place: Match::parse(data, field(json, "location_predicate")?)?,
            range: json.get("position_predicate").map(Range::parse).transpose()?.flatten(),
            state: block_state(data, field(json, "output_state")?)?,
            loot,
        })
    }

    pub fn new(input: Match, place: Match, state: u16, loot: Option<&str>) -> Self {
        Self { input, place, range: None, state, loot: loot.map(Into::into) }
    }

    fn applies(&self, region: &Region<'_>, random: &mut Random, block: &Block, reference: BlockPos) -> bool {
        self.input.fits(region.tables, random, block.state, block.p)
            && self.place.fits(region.tables, random, region.get(block.p), block.p)
            && self.range.as_ref().is_none_or(|range| range.fits(random, block.p, reference))
    }

    fn output(&self, random: &mut Random, nbt: Option<Arc<Compound>>) -> Option<Arc<Compound>> {
        let Some(loot) = &self.loot else { return nbt };
        let mut nbt = nbt.map(|nbt| (*nbt).clone()).unwrap_or_default();
        nbt.put("LootTable", &**loot);
        nbt.put("LootTableSeed", Nbt::Long(random.long()));
        Some(Arc::new(nbt))
    }
}

pub enum Match {
    Always,
    Blocks(BlockSet),
    State(u16),
    /// Applies only in some of the cases.
    Chance(Box<Match>, f32),
    Height(i32, i32),
    Any(Vec<Match>),
    All(Vec<Match>),
    Not(Box<Match>),
}

impl Match {
    pub fn parse(data: &GameData, json: &Value) -> Result<Self> {
        let rules = || list(json, "rules")?.iter().map(|rule| Self::parse(data, rule)).collect::<Result<Vec<_>>>();
        let chance = |inner: Self| Ok::<_, String>(Self::Chance(Box::new(inner), float(json, "probability")?));
        Ok(match rc_data::short(text(json, "predicate_type")?) {
            "always_true" => Self::Always,
            "block_match" => Self::Blocks(block_set(data, field(json, "block")?)?),
            "random_block_match" => chance(Self::Blocks(block_set(data, field(json, "block")?)?))?,
            "tag_match" => Self::Blocks(data.block_set(rc_data::short(text(json, "tag")?))),
            "blockstate_match" => Self::State(block_state(data, field(json, "block_state")?)?),
            "random_blockstate_match" => chance(Self::State(block_state(data, field(json, "block_state")?)?))?,
            "height_match" => Self::Height(int(json, "min_inclusive")?, int(json, "max_inclusive")?),
            "any_of" => Self::Any(rules()?),
            "all_of" => Self::All(rules()?),
            "not" => Self::Not(Box::new(Self::parse(data, field(json, "rule")?)?)),
            other => return Err(format!("Unknown rule {other}")),
        })
    }

    pub fn fits(&self, tables: &Tables, random: &mut Random, state: u16, p: BlockPos) -> bool {
        match self {
            Self::Always => true,
            Self::Blocks(blocks) => blocks.contains(tables.block(state)),
            Self::State(wanted) => state == *wanted,
            Self::Chance(inner, chance) => inner.fits(tables, random, state, p) && random.f32() < *chance,
            Self::Height(min, max) => (*min..=*max).contains(&p.y),
            Self::Any(rules) => rules.iter().any(|rule| rule.fits(tables, random, state, p)),
            Self::All(rules) => rules.iter().all(|rule| rule.fits(tables, random, state, p)),
            Self::Not(rule) => !rule.fits(tables, random, state, p),
        }
    }
}

/// Probability that changes with the distance along an axis.
struct Range {
    chance: [f32; 2],
    distance: [i32; 2],
    /// Without an axis all three directions count.
    axis: Option<usize>,
}

impl Range {
    fn parse(json: &Value) -> Result<Option<Self>> {
        let axis = match rc_data::short(text(json, "predicate_type")?) {
            "always_true" => return Ok(None),
            "linear_pos" => None,
            "axis_aligned_linear_pos" => {
                let name = json["axis"].as_str().unwrap_or("y");
                Some(AXES.iter().position(|axis| *axis == name).ok_or_else(|| format!("Unknown axis {name}"))?)
            }
            other => return Err(format!("Unknown rule {other}")),
        };
        let number = |key: &str| json[key].as_f64().unwrap_or_default();
        Ok(Some(Self {
            chance: ["min_chance", "max_chance"].map(|key| number(key) as f32),
            distance: ["min_dist", "max_dist"].map(|key| number(key) as i32),
            axis,
        }))
    }

    fn fits(&self, random: &mut Random, p: BlockPos, reference: BlockPos) -> bool {
        // Order as in `AXES`
        let by = [p.y - reference.y, p.z - reference.z, p.x - reference.x].map(i32::abs);
        let distance = self.axis.map_or_else(|| by.iter().sum(), |axis| by[axis]);
        let ([min, max], [from, to]) = (self.distance, self.chance);
        let along = ((distance - min) as f32 / (max - min) as f32).clamp(0.0, 1.0);
        random.f32() <= from + along * (to - from)
    }
}

/// Places one of several templates, randomly rotated, such as fragments of camps.
pub struct Placement {
    templates: Weighted<(Arc<Template>, Vec<Turn>)>,
    processors: Vec<Processor>,
}

impl Placement {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let templates = Weighted::parse(list(json, "templates")?, |entry| {
            let turns = match entry.get("rotations").and_then(Value::as_array) {
                None => Turn::ALL.to_vec(),
                Some(names) => names.iter().map(|name| parse_turn(name.as_str())).collect::<Result<_>>()?,
            };
            Ok((library.template(text(entry, "id")?)?, turns))
        })?;
        let processors = json.get("processors").map_or(Ok(Vec::new()), |json| Processor::parse_all(library, json))?;
        Ok(Self { templates, processors })
    }
}

pub fn parse_turn(name: Option<&str>) -> Result<Turn> {
    Ok(match name {
        Some("none") => Turn::NONE,
        Some("clockwise_90") => Turn::RIGHT,
        Some("180") => Turn::HALF,
        Some("counterclockwise_90") => Turn::LEFT,
        other => return Err(format!("Unknown rotation {other:?}")),
    })
}

impl Feature for Placement {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let Some((template, turns)) = self.templates.pick(random) else { return false };
        let turn = *random.pick(turns);
        let [width, _, depth] = template.size;
        let p = p.steps(turn.face(WEST), width / 2).steps(turn.face(NORTH), depth / 2);
        let settings = Settings {
            pose: turn.into(),
            processors: self.processors.iter().collect(),
            shares_random: true,
            ..Settings::default()
        };
        template.place(region, random, p, p, &settings)
    }
}
