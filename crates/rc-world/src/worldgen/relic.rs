//! Single structures: treasures, igloos, huts, wrecks, ruins, portals and temples.

use std::sync::{Arc, OnceLock};

use rc_data::GameData;
use rc_protocol::{BlockPos, Compound, Nbt};
use serde_json::Value;

use super::cells::{Bounds, block_box};
use super::frame::{Drawing, Frame, facing_box, place_chest};
use super::predicate::block_set;
use super::proto::{RAW_FLOOR, RAW_SURFACE};
use super::random::Random;
use super::shape::{ALL, DOWN, FACES, HORIZONTAL, UP, opposite};
use super::stone::sealed;
use super::structure::{Model, Part, Piece, Plan, Site, Works};
use super::template::{Match, Pose, Processor, Rule, Settings, Turn};
use super::turn::Flip;
use super::values::{Ints, field, flag, float};
use super::{MAX_Y, MIN_Y, SEA_LEVEL, city, fortress, mansion, mine, monument, stronghold};

type Result<T> = std::result::Result<T, String>;

pub fn plan(data: &'static GameData, kind: &str, json: &Value) -> Result<Option<Box<dyn Plan>>> {
    Ok(Some(match kind {
        "fortress" => Box::new(fortress::Fortress::new(data)?),
        "nether_fossil" => Box::new(fortress::Fossils::new(data, json)?),
        "buried_treasure" => Box::new(Treasure::new(data)?),
        "igloo" => Box::new(Igloo::new(data)?),
        "swamp_hut" => Box::new(Hut(Arc::new(Drawing::parse(data, HUT)?), state(data, "oak_log")?)),
        "shipwreck" => Box::new(Wreck::new(data, flag(json, "is_beached"))?),
        "ocean_ruin" => Box::new(Sunken::new(data, json)?),
        "ruined_portal" => Box::new(Portal::new(data, json)?),
        "desert_pyramid" => Box::new(Pyramid(Arc::new(Sandstone::new(data)?))),
        "jungle_temple" => Box::new(Temple(Arc::new(TempleParts::new(data)?))),
        "mineshaft" => Box::new(mine::Mine::new(data, json)?),
        "stronghold" => Box::new(stronghold::Stronghold::new(data)?),
        "ocean_monument" => Box::new(monument::Monument::new(data)?),
        "woodland_mansion" => Box::new(mansion::Mansion::new(data)?),
        "end_city" => Box::new(city::City::new(data)),
        _ => return Ok(None),
    }))
}

pub fn state(data: &GameData, name: &str) -> Result<u16> {
    data.parse_state(name).ok_or_else(|| format!("Unknown block {name}"))
}

/// Resident of a structure that does not disappear on its own.
pub fn resident(id: &str) -> Compound {
    Compound::new().with("id", Nbt::String(format!("minecraft:{id}"))).with("PersistenceRequired", Nbt::Byte(1))
}

pub fn settle_in(works: &mut Works<'_, '_>, id: &str, p: BlockPos) {
    let pos = [f64::from(p.x) + 0.5, f64::from(p.y), f64::from(p.z) + 0.5];
    works.region.invite(resident(id), pos);
}

// --- Pieces from templates

/// Places a template and reports what should be at its markers.
pub fn cast(
    works: &mut Works<'_, '_>,
    random: &mut Random,
    model: &Model,
    p: BlockPos,
    mut settings: Settings<'_>,
    mut marker: impl FnMut(&mut Works<'_, '_>, &mut Random, &str, BlockPos),
) {
    settings.clip = Some(works.clip);
    let pose = settings.pose;
    let template = model.get();
    if template.place(works.region, random, p, works.reference, &settings) {
        for (name, p) in template.markers(p, &pose) {
            if works.clip.contains(p) {
                marker(works, random, &name, p);
            }
        }
        for (p, state) in template.plugs(works.region.tables.data, p, &pose) {
            if works.clip.contains(p) {
                works.region.set(p, state);
            }
        }
    }
}

// --- Buried treasure

struct Treasure {
    bed: Arc<[u16]>,
    sand: u16,
}

impl Treasure {
    fn new(data: &GameData) -> Result<Self> {
        let bed = ["sandstone", "stone", "andesite", "granite", "diorite"].map(|name| state(data, name));
        Ok(Self { bed: bed.into_iter().collect::<Result<_>>()?, sand: state(data, "sand")? })
    }
}

impl Plan for Treasure {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        if !site.suits_center(RAW_FLOOR) {
            return Vec::new();
        }
        let p = site.corner(90).offset(9, 0, 9);
        vec![Piece::new(Bounds { min: p, max: p }, Self { bed: self.bed.clone(), sand: self.sand })]
    }
}

impl Part for Treasure {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let corner = works.bounds.min;
        let region = &mut *works.region;
        let tables = region.tables;
        let loose = |state: u16| tables.data.is_air(state) || tables.is_liquid(state);
        let mut p = BlockPos::new(corner.x, region.height(RAW_FLOOR, corner.x, corner.z), corner.z);
        while p.y > MIN_Y {
            let (here, bed) = (region.get(p), region.get(p.step(DOWN)));
            if self.bed.iter().any(|state| tables.is(bed, *state)) {
                let cover = if loose(here) { self.sand } else { here };
                for face in ALL {
                    let near = p.step(face);
                    if loose(region.get(near)) {
                        let hangs = loose(region.get(near.step(DOWN))) && face != UP;
                        region.set(near, if hangs { bed } else { cover });
                    }
                }
                place_chest(works, random, p, "chests/buried_treasure");
                return;
            }
            p.y -= 1;
        }
    }
}

// --- Igloo

struct Igloo {
    models: Arc<[Model; 3]>,
    rules: Arc<Processor>,
    blocks: [u16; 2],
}

/// Pivot and offset of the dome, shaft and basement
const IGLOO: [([i32; 2], [i32; 3]); 3] = [([3, 5], [0, 0, 0]), ([1, 1], [2, -3, 4]), ([3, 7], [0, -3, -2])];

struct IglooPart {
    models: Arc<[Model; 3]>,
    rules: Arc<Processor>,
    blocks: [u16; 2],
    level: usize,
    p: BlockPos,
    pose: Pose,
}

impl Igloo {
    fn new(data: &'static GameData) -> Result<Self> {
        let model = |name: &str| Model::new(data, name);
        Ok(Self {
            models: Arc::new([model("igloo/top"), model("igloo/middle"), model("igloo/bottom")]),
            rules: Arc::new(Processor::ignore(data, &["structure_block"])),
            blocks: [state(data, "ladder")?, state(data, "snow_block")?],
        })
    }
}

impl Plan for Igloo {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        if !site.suits_center(RAW_SURFACE) {
            return Vec::new();
        }
        let origin = site.corner(90);
        let turn = *site.random.pick(&Turn::ALL);
        let piece = |level: usize, depth: i32| {
            let (pivot, [dx, dy, dz]) = IGLOO[level];
            let pose = Pose { flip: Flip::None, turn, pivot };
            let p = origin.offset(dx, dy - depth, dz);
            let (models, rules) = (self.models.clone(), self.rules.clone());
            let part = IglooPart { models, rules, blocks: self.blocks, level, p, pose };
            Piece::new(self.models[level].get().bounds(p, &pose), part)
        };
        let mut pieces = Vec::new();
        if site.random.f64() < 0.5 {
            let depth = site.random.below(8) + 4;
            pieces.push(piece(2, depth * 3));
            pieces.extend((0..depth - 1).map(|i| piece(1, i * 3)));
        }
        pieces.push(piece(0, 0));
        pieces
    }
}

impl Part for IglooPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let [dx, _, dz] = IGLOO[self.level].1;
        let door = self.pose.apply(BlockPos::new(3 - dx, 0, -dz));
        let door = self.p.offset(door.x, 0, door.z);
        let height = works.raw_height(RAW_SURFACE, door.x, door.z);
        let p = self.p.offset(0, height - 91, 0);
        let settings =
            Settings { pose: self.pose, processors: vec![&*self.rules], floods: false, ..Settings::default() };
        cast(works, random, &self.models[self.level], p, settings, |works, random, name, p| {
            if name == "chest" {
                let region = &mut *works.region;
                region.set(p, region.tables.blocks.air);
                if region.tables.is(region.get(p.step(DOWN)), region.tables.blocks.chest) {
                    region.furnish(p.step(DOWN), sealed("chest", "chests/igloo_chest", random.long()));
                }
            }
        });
        if self.level == 0 {
            let hatch = self.pose.apply(BlockPos::new(3, 0, 5));
            let hatch = p.offset(hatch.x, hatch.y, hatch.z);
            let below = works.region.get(hatch.step(DOWN));
            let [ladder, snow] = self.blocks;
            if !works.region.tables.data.is_air(below) && !works.region.tables.is(below, ladder) {
                works.region.set(hatch, snow);
            }
        }
    }
}

// --- Swamp hut

const HUT: &str = "
1 1 1 5 1 7 spruce_planks; 1 4 2 5 4 7 spruce_planks; 2 1 0 4 1 0 spruce_planks; 2 2 2 3 3 2 spruce_planks
1 2 3 1 3 6 spruce_planks; 5 2 3 5 3 6 spruce_planks; 2 2 7 4 3 7 spruce_planks
1 0 2 1 3 2 oak_log; 5 0 2 5 3 2 oak_log; 1 0 7 1 3 7 oak_log; 5 0 7 5 3 7 oak_log
2 3 2 oak_fence; 3 3 7 oak_fence; 1 3 4 air; 5 3 4 air; 5 3 5 air; 1 3 5 potted_red_mushroom
3 2 6 crafting_table; 4 2 6 cauldron; 1 2 1 oak_fence; 5 2 1 oak_fence
0 4 1 6 4 1 spruce_stairs[facing=north]; 0 4 2 0 4 7 spruce_stairs[facing=east]
6 4 2 6 4 7 spruce_stairs[facing=west]; 0 4 8 6 4 8 spruce_stairs[facing=south]
0 4 1 spruce_stairs[facing=north,shape=outer_right]; 6 4 1 spruce_stairs[facing=north,shape=outer_left]
0 4 8 spruce_stairs[facing=south,shape=outer_left]; 6 4 8 spruce_stairs[facing=south,shape=outer_right]
";

struct Hut(Arc<Drawing>, u16);

struct HutPart(Arc<Drawing>, u16, usize);

impl Plan for Hut {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        if !site.suits_center(RAW_SURFACE) {
            return Vec::new();
        }
        let facing = *site.random.pick(&HORIZONTAL);
        let bounds = facing_box(site.corner(64), facing, [7, 7, 9]);
        vec![Piece::new(bounds, HutPart(self.0.clone(), self.1, facing))]
    }
}

impl Part for HutPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let bounds = works.bounds.at_height(works.mean_ground());
        let mut frame = Frame::new(works, bounds, Some(self.2));
        frame.draw(&self.0, random);
        for (x, z) in [(1, 2), (5, 2), (1, 7), (5, 7)] {
            frame.pillar_down(self.1, x, -1, z);
        }
        let home = frame.at(2, 2, 5);
        if works.clip.contains(home) {
            settle_in(works, "witch", home);
            settle_in(works, "cat", home);
        }
    }
}

// --- Shipwreck

/// Position and extent of the wrecks: only some lie on the beach.
const WRECKS: [(&str, bool); 10] = [
    ("with_mast", true),
    ("upsidedown_full", false),
    ("upsidedown_fronthalf", false),
    ("upsidedown_backhalf", false),
    ("sideways_full", true),
    ("sideways_fronthalf", true),
    ("sideways_backhalf", true),
    ("rightsideup_full", true),
    ("rightsideup_fronthalf", true),
    ("rightsideup_backhalf", true),
];

struct Wreck {
    models: Vec<Arc<Model>>,
    rules: Arc<Processor>,
    beached: bool,
}

struct WreckPart {
    model: Arc<Model>,
    rules: Arc<Processor>,
    beached: bool,
    p: BlockPos,
    pose: Pose,
    height: OnceLock<i32>,
}

impl Wreck {
    fn new(data: &'static GameData, beached: bool) -> Result<Self> {
        let whole = WRECKS.iter().filter(|(_, ashore)| *ashore || !beached).map(|(name, _)| (*name).to_owned());
        let rotten =
            WRECKS.iter().filter(|(name, _)| !beached || !name.starts_with("sideways") && !name.starts_with("up"));
        let names = whole.chain(rotten.map(|(name, _)| format!("{name}_degraded")));
        let models = names.map(|name| Arc::new(Model::new(data, &format!("shipwreck/{name}"))));
        Ok(Self {
            models: models.collect(),
            rules: Arc::new(Processor::ignore(data, &["structure_block", "air"])),
            beached,
        })
    }

    const fn map(beached: bool) -> usize {
        if beached { RAW_SURFACE } else { RAW_FLOOR }
    }
}

impl Plan for Wreck {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        let map = Self::map(self.beached);
        if !site.suits_center(map) {
            return Vec::new();
        }
        let turn = *site.random.pick(&Turn::ALL);
        let model = site.random.pick(&self.models).clone();
        let pose = Pose { flip: Flip::None, turn, pivot: [4, 15] };
        let p = site.corner(90);
        let template = model.get();
        let bounds = template.bounds(p, &pose);
        let height = OnceLock::new();
        if template.size[0] > 32 || template.size[1] > 32 {
            let [width, _, depth] = bounds.size();
            let corners = site.corners(map, bounds.min.x, bounds.min.z, width, depth);
            let lowest = corners.into_iter().min().unwrap_or(0);
            _ = height.set(match self.beached {
                true => lowest - template.size[1] / 2 - site.random.below(3),
                false => corners.iter().sum::<i32>() / 4,
            });
        }
        let part = WreckPart { rules: self.rules.clone(), beached: self.beached, model, p, pose, height };
        vec![Piece::new(bounds, part)]
    }
}

impl Part for WreckPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let [width, tall, depth] = self.model.get().size;
        if self.beached && width <= 32 && tall <= 32 && works.at_source() {
            random.below(3);
        }
        let height = *self.height.get_or_init(|| {
            let columns = (0..depth).flat_map(|z| (0..width).map(move |x| (x, z)));
            let map = Wreck::map(self.beached);
            let heights = columns.map(|(x, z)| works.raw_height(map, self.p.x + x, self.p.z + z));
            match self.beached {
                true => heights.min().unwrap_or(MAX_Y) - tall / 2 - works.first.clone().below(3),
                false => heights.sum::<i32>() / (width * depth).max(1),
            }
        });
        let p = BlockPos::new(self.p.x, height, self.p.z);
        let settings = Settings { pose: self.pose, processors: vec![&*self.rules], ..Settings::default() };
        cast(works, random, &self.model, p, settings, |works, random, name, p| {
            let loot = match name {
                "map_chest" => "chests/shipwreck_map",
                "treasure_chest" => "chests/shipwreck_treasure",
                "supply_chest" => "chests/shipwreck_supply",
                _ => return,
            };
            let region = &mut *works.region;
            if region.tables.is(region.get(p.step(DOWN)), region.tables.blocks.chest) {
                region.furnish(p.step(DOWN), sealed("chest", loot, random.long()));
            }
        });
    }
}

// --- Ruins in the sea

struct SunkenParts {
    /// Small and large ruins, one row per kind
    models: [Vec<Vec<Model>>; 2],
    /// Per row, how much of it still stands
    air: Processor,
    relics: Processor,
}

struct Sunken {
    parts: Arc<SunkenParts>,
    large: f32,
    cluster: f32,
}

struct SunkenPart {
    parts: Arc<SunkenParts>,
    size: usize,
    row: usize,
    index: usize,
    decay: Processor,
    p: BlockPos,
    turn: Turn,
}

impl Sunken {
    fn new(data: &'static GameData, json: &Value) -> Result<Self> {
        let warm = json["biome_temp"].as_str() == Some("warm");
        let row = |name: &str, numbers: &[i32]| {
            let models = numbers.iter().map(|i| Model::new(data, &format!("underwater_ruin/{name}_{i}")));
            models.collect::<Vec<_>>()
        };
        let small = [1, 2, 3, 4, 5, 6, 7, 8];
        let models = if warm {
            [vec![row("warm", &small)], vec![row("big_warm", &[4, 5, 6, 7])]]
        } else {
            let rows = |prefix: &str, numbers: &[i32]| {
                let rows = ["brick", "cracked", "mossy"].iter().map(|name| row(&format!("{prefix}{name}"), numbers));
                rows.collect::<Vec<_>>()
            };
            [rows("", &small), rows("big_", &[1, 2, 3, 8])]
        };
        let (from, to, loot) = match warm {
            true => ("sand", "suspicious_sand", "minecraft:archaeology/ocean_ruin_warm"),
            false => ("gravel", "suspicious_gravel", "minecraft:archaeology/ocean_ruin_cold"),
        };
        let from = Match::Blocks(block_set(data, &Value::from(from))?);
        let rule = Rule::new(from, Match::Always, state(data, to)?, Some(loot));
        let relics = Processor::Capped(Box::new(Processor::Rules(vec![rule])), Ints::parse(&Value::from(5))?);
        let air = Processor::ignore(data, &["structure_block", "air"]);
        Ok(Self {
            parts: Arc::new(SunkenParts { models, air, relics }),
            large: float(json, "large_probability")?,
            cluster: float(json, "cluster_probability")?,
        })
    }

    fn add(&self, random: &mut Random, p: BlockPos, turn: Turn, large: bool, pieces: &mut Vec<Piece>) {
        let size = usize::from(large);
        let rows = &self.parts.models[size];
        let index = random.below(rows[0].len() as i32) as usize;
        for (row, whole) in [if large { 0.9 } else { 0.8 }, 0.7, 0.5].into_iter().enumerate().take(rows.len()) {
            let bounds = rows[row][index].get().bounds(p, &turn.into());
            let decay = Processor::Rot(None, whole);
            pieces.push(Piece::new(bounds, SunkenPart { parts: self.parts.clone(), size, row, index, decay, p, turn }));
        }
    }
}

impl Plan for Sunken {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        if !site.suits_center(RAW_FLOOR) {
            return Vec::new();
        }
        let p = site.corner(90);
        let random = &mut site.random;
        let turn = *random.pick(&Turn::ALL);
        let mut pieces = Vec::new();
        let large = random.f32() <= self.large;
        self.add(random, p, turn, large, &mut pieces);
        if !large || random.f32() > self.cluster {
            return pieces;
        }
        let corners = |p: BlockPos, turn: Turn, x: i32, z: i32| {
            let far = Pose::from(turn).apply(BlockPos::new(x, 0, z));
            Bounds::around([p, p.offset(far.x, 0, far.z)]).unwrap_or(Bounds { min: p, max: p })
        };
        let center = corners(p, turn, 15, 15);
        // Eight places around it: base offset and leeway in x and z
        const PLACES: [[i32; 6]; 8] = [
            [-16, 1, 8, 16, 1, 7],
            [-16, 1, 8, 0, 1, 7],
            [-16, 1, 8, -16, 4, 8],
            [0, 1, 7, 16, 1, 7],
            [0, 1, 7, -16, 4, 6],
            [16, 1, 7, 16, 3, 8],
            [16, 1, 7, 0, 1, 7],
            [16, 1, 7, -16, 4, 8],
        ];
        let mut places = PLACES
            .map(|[x, x0, x1, z, z0, z1]| {
                let dx = x + random.between(x0, x1);
                center.min.offset(dx, 0, z + random.between(z0, z1))
            })
            .to_vec();
        for _ in 0..random.between(4, 8) {
            if places.is_empty() {
                break;
            }
            let p = places.remove(random.below(places.len() as i32) as usize);
            let turn = *random.pick(&Turn::ALL);
            if !corners(p, turn, 5, 6).meets(&center) {
                self.add(random, p, turn, false, &mut pieces);
            }
        }
        pieces
    }
}

impl SunkenPart {
    /// Sinks to the lowest point if a large part of the ruin would hang in the air.
    fn settle(&self, works: &Works<'_, '_>, p: BlockPos, corner: BlockPos) -> i32 {
        let region = &*works.region;
        let sinks = |p: BlockPos| {
            let state = region.get(p);
            region.tables.data.is_air(state)
                || region.tables.data.fluid[usize::from(state)] == 1
                || region.tables.ice.contains(region.tables.block(state))
        };
        let (mut lowest, mut hollow) = (512, 0);
        for z in p.z.min(corner.z)..=p.z.max(corner.z) {
            for x in p.x.min(corner.x)..=p.x.max(corner.x) {
                let mut floor = p.y - 1;
                while floor > MIN_Y + 1 && sinks(BlockPos::new(x, floor, z)) {
                    floor -= 1;
                }
                lowest = lowest.min(floor);
                hollow += i32::from(floor < p.y - 3);
            }
        }
        if p.y - 1 - lowest > 2 && hollow > (p.x - corner.x).abs() - 2 { lowest + 1 } else { p.y }
    }
}

impl Part for SunkenPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let model = &self.parts.models[self.size][self.row][self.index];
        let height = works.raw_height(RAW_FLOOR, self.p.x, self.p.z);
        let p = BlockPos::new(self.p.x, height, self.p.z);
        let pose = Pose::from(self.turn);
        let [width, _, depth] = model.get().size;
        let far = pose.apply(BlockPos::new(width - 1, 0, depth - 1));
        let p = BlockPos::new(p.x, self.settle(works, p, p.offset(far.x, 0, far.z)), p.z);
        let processors = vec![&self.decay, &self.parts.air, &self.parts.relics];
        let settings = Settings { pose, processors, ..Settings::default() };
        cast(works, random, model, p, settings, |works, random, name, p| match name {
            "chest" => {
                let region = &mut *works.region;
                let wet = if region.is_water(p) { "true" } else { "false" };
                region.set(p, region.tables.data.with(region.tables.blocks.chest, "waterlogged", wet));
                let loot = ["chests/underwater_ruin_small", "chests/underwater_ruin_big"][self.size];
                region.furnish(p, sealed("chest", loot, random.long()));
            }
            "drowned" => {
                settle_in(works, "drowned", p);
                let blocks = works.region.tables.blocks;
                works.region.set(p, if p.y > SEA_LEVEL { blocks.air } else { blocks.water });
            }
            _ => {}
        });
    }
}

// --- Ruined portal

#[derive(Clone, Copy, PartialEq, Eq)]
enum Depth {
    Surface,
    HalfBuried,
    SeaFloor,
    Mountain,
    Underground,
    Nether,
}

struct Setup {
    depth: Depth,
    air_pocket: f32,
    mossiness: f32,
    overgrown: bool,
    vines: bool,
    can_freeze: bool,
    blackstone: bool,
    weight: f32,
}

struct PortalBlocks {
    netherrack: u16,
    magma: u16,
    obsidian: u16,
    leaves: u16,
    keep: rc_data::BlockSet,
}

struct Portal {
    data: &'static GameData,
    setups: Arc<[Setup]>,
    models: Vec<Arc<Model>>,
    blocks: Arc<PortalBlocks>,
}

struct PortalPart {
    setups: Arc<[Setup]>,
    setup: usize,
    model: Arc<Model>,
    blocks: Arc<PortalBlocks>,
    p: BlockPos,
    pose: Pose,
    cold: bool,
    processors: Vec<Processor>,
}

const PORTALS: usize = 10;

impl Portal {
    fn new(data: &'static GameData, json: &Value) -> Result<Self> {
        let setups = field(json, "setups")?.as_array().ok_or("Structure variants expected")?.iter().map(|json| {
            Ok(Setup {
                depth: match super::values::text(json, "placement")? {
                    "on_land_surface" => Depth::Surface,
                    "partly_buried" => Depth::HalfBuried,
                    "on_ocean_floor" => Depth::SeaFloor,
                    "in_mountain" => Depth::Mountain,
                    "underground" => Depth::Underground,
                    "in_nether" => Depth::Nether,
                    other => return Err(format!("Unknown placement {other}")),
                },
                air_pocket: float(json, "air_pocket_probability")?,
                mossiness: float(json, "mossiness")?,
                overgrown: flag(json, "overgrown"),
                vines: flag(json, "vines"),
                can_freeze: flag(json, "can_be_cold"),
                blackstone: flag(json, "replace_with_blackstone"),
                weight: float(json, "weight")?,
            })
        });
        let names = (1..=PORTALS).map(|i| format!("portal_{i}")).chain((1..=3).map(|i| format!("giant_portal_{i}")));
        let models = names.map(|name| Arc::new(Model::new(data, &format!("ruined_portal/{name}"))));
        Ok(Self {
            data,
            setups: setups.collect::<Result<_>>()?,
            models: models.collect(),
            blocks: Arc::new(PortalBlocks {
                netherrack: state(data, "netherrack")?,
                magma: state(data, "magma_block")?,
                obsidian: state(data, "obsidian")?,
                leaves: state(data, "jungle_leaves[persistent=true]")?,
                keep: data.block_set("features_cannot_replace"),
            }),
        })
    }

    fn processors(&self, setup: &Setup, cold: bool, air_pocket: bool) -> Result<Vec<Processor>> {
        let data = self.data;
        let swap = |from: &str, chance: Option<f32>, to: &str| -> Result<Rule> {
            let blocks = Match::Blocks(block_set(data, &Value::from(from))?);
            let input = chance.map_or(Match::Any(Vec::new()), |chance| Match::Chance(Box::new(Match::Always), chance));
            let input = if chance.is_some() { Match::All(vec![blocks, input]) } else { blocks };
            Ok(Rule::new(input, Match::Always, state(data, to)?, None))
        };
        let mut rules = vec![swap("gold_block", Some(0.3), "air")?];
        rules.push(match (setup.depth, cold) {
            (Depth::SeaFloor, _) => swap("lava", None, "magma_block")?,
            (_, true) => swap("lava", None, "netherrack")?,
            _ => swap("lava", Some(0.2), "magma_block")?,
        });
        if !cold {
            rules.push(swap("netherrack", Some(0.07), "magma_block")?);
        }
        let ignored: &[&str] = if air_pocket { &["structure_block"] } else { &["structure_block", "air"] };
        let mut all = vec![
            Processor::ignore(data, ignored),
            Processor::Rules(rules),
            Processor::age(data, setup.mossiness)?,
            Processor::Protected(self.blocks.keep.clone()),
            Processor::Lava,
        ];
        if setup.blackstone {
            all.push(Processor::blackstone(data)?);
        }
        Ok(all)
    }
}

impl Plan for Portal {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        let random = &mut site.random;
        let mut index = 0;
        if self.setups.len() > 1 {
            let total: f32 = self.setups.iter().map(|setup| setup.weight).sum();
            let mut pick = random.f32();
            let chosen = self.setups.iter().position(|setup| {
                pick -= setup.weight / total;
                pick < 0.0
            });
            index = chosen.unwrap_or(0);
        }
        let setup = &self.setups[index];
        let air_pocket = setup.air_pocket > 0.0 && (setup.air_pocket >= 1.0 || random.f32() < setup.air_pocket);
        let giant = random.f32() < 0.05;
        let models = if giant { &self.models[PORTALS..] } else { &self.models[..PORTALS] };
        let model = random.pick(models).clone();
        let template = model.get();
        let turn = *random.pick(&Turn::ALL);
        let flip = if random.f32() < 0.5 { Flip::None } else { Flip::Front };
        let pose = Pose { flip, turn, pivot: [template.size[0] / 2, template.size[2] / 2] };
        let base = site.corner(0);
        let bounds = template.bounds(base, &pose);
        let center = bounds.center();
        let map = if setup.depth == Depth::SeaFloor { RAW_FLOOR } else { RAW_SURFACE };
        let surface = site.world.floor(map, center.x, center.z) - 1;

        let (lowest, tall) = (site.world.tables.dim.min_y() + 15, bounds.size()[1]);
        let random = &mut site.random;
        let within = |random: &mut Random, min: i32| {
            if min < surface - tall { random.between(min, surface - tall) } else { surface - tall }
        };
        let mut y = match setup.depth {
            Depth::Nether if air_pocket => random.between(32, 100),
            Depth::Nether if random.f32() < 0.5 => random.between(27, 29),
            Depth::Nether => random.between(29, 100),
            Depth::Mountain => within(random, 70),
            Depth::Underground => within(random, lowest),
            Depth::HalfBuried => surface - tall + random.between(2, 8),
            Depth::Surface | Depth::SeaFloor => surface,
        };
        let Bounds { min, max } = bounds;
        let corners = [(min.x, min.z), (max.x, min.z), (min.x, max.z), (max.x, max.z)];
        let columns = corners.map(|(x, z)| site.world.raw_column(x, z));
        let opaque = &site.world.tables.opaque;
        let solid = |y: i32| columns.iter().filter(|c| opaque.closes(c[(y - MIN_Y) as usize], map)).count();
        while y > lowest && (y >= MAX_Y || solid(y) < 3) {
            y -= 1;
        }
        let p = BlockPos::new(base.x, y, base.z);
        if !site.suits(p) {
            return Vec::new();
        }
        let cold = setup.can_freeze && site.world.tables.temperatures.is_cold(site.biome(p), p.x, p.y, p.z);
        let Ok(processors) = self.processors(setup, cold, air_pocket) else { return Vec::new() };
        let bounds = template.bounds(p, &pose);
        let (setups, blocks) = (self.setups.clone(), self.blocks.clone());
        vec![Piece::new(bounds, PortalPart { setups, setup: index, model, blocks, p, pose, cold, processors })]
    }
}

impl PortalPart {
    fn replaces(&self, works: &Works<'_, '_>, p: BlockPos) -> bool {
        let region = &*works.region;
        let state = region.get(p);
        let tables = region.tables;
        !tables.is(state, tables.blocks.air)
            && !tables.is(state, self.blocks.obsidian)
            && !self.blocks.keep.contains(tables.block(state))
            && (self.setups[self.setup].depth == Depth::Nether || !tables.is(state, tables.blocks.lava))
    }

    fn scorch(&self, works: &mut Works<'_, '_>, random: &mut Random, p: BlockPos) {
        if self.replaces(works, p) {
            let glows = !self.cold && random.f32() < 0.07;
            works.region.set(p, if glows { self.blocks.magma } else { self.blocks.netherrack });
        }
    }

    fn drip(&self, works: &mut Works<'_, '_>, random: &mut Random, mut p: BlockPos) {
        self.scorch(works, random, p);
        let mut left = 8;
        while left > 0 && random.f32() < 0.5 {
            p.y -= 1;
            left -= 1;
            self.scorch(works, random, p);
        }
    }

    fn sprout(&self, works: &mut Works<'_, '_>, random: &mut Random, p: BlockPos) {
        let region = &mut *works.region;
        if random.f32() < 0.5 && region.tables.is(region.get(p), self.blocks.netherrack) && region.is_air(p.step(UP)) {
            region.set(p.step(UP), self.blocks.leaves);
        }
    }

    fn spread(&self, works: &mut Works<'_, '_>, random: &mut Random, setup: &Setup) {
        /// This is how likely netherrack is at this distance.
        const CHANCES: [f32; 14] = [1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.9, 0.9, 0.8, 0.7, 0.6, 0.4, 0.2];
        let bounds = works.bounds;
        let center = bounds.center();
        let [width, _, depth] = bounds.size();
        let shift = random.below((8 - (width + depth) / 2 / 2).max(1));
        let map = if setup.depth == Depth::SeaFloor { RAW_FLOOR } else { RAW_SURFACE };
        let follows = matches!(setup.depth, Depth::Surface | Depth::SeaFloor);
        let reach = CHANCES.len() as i32;
        for dx in -reach..=reach {
            for dz in -reach..=reach {
                let Some(chance) = CHANCES.get((dx.abs() + dz.abs() + shift) as usize) else { continue };
                if random.f64() >= f64::from(*chance) {
                    continue;
                }
                let (x, z) = (center.x + dx, center.z + dz);
                let surface = works.region.height(map, x, z) - 1;
                let y = if follows { surface } else { surface.min(bounds.min.y) };
                let p = BlockPos::new(x, y, z);
                if (y - bounds.min.y).abs() <= 3 && self.replaces(works, p) {
                    self.scorch(works, random, p);
                    if setup.overgrown {
                        self.sprout(works, random, p);
                    }
                    self.drip(works, random, p.step(DOWN));
                }
            }
        }
    }
}

impl Part for PortalPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let bounds = works.bounds;
        // The whole portal is created at once, from the chunk its center lies in.
        if !works.clip.contains(bounds.center()) {
            return;
        }
        let setup = &self.setups[self.setup];
        works.clip = works.clip.joined(&bounds);
        let settings =
            Settings { pose: self.pose, processors: self.processors.iter().collect(), ..Settings::default() };
        cast(works, random, &self.model, self.p, settings, |_, _, _, _| ());
        self.spread(works, random, setup);
        for x in bounds.min.x + 1..bounds.max.x {
            for z in bounds.min.z + 1..bounds.max.z {
                let p = BlockPos::new(x, bounds.min.y, z);
                if works.region.tables.is(works.region.get(p), self.blocks.netherrack) {
                    self.drip(works, random, p.step(DOWN));
                }
            }
        }
        if !setup.vines && !setup.overgrown {
            return;
        }
        for p in block_box(bounds.min, bounds.max) {
            if setup.vines {
                let region = &mut *works.region;
                let (state, tables) = (region.get(p), region.tables);
                if !tables.data.is_air(state) && !tables.is(state, tables.blocks.vine) {
                    let face = *random.pick(&HORIZONTAL);
                    if region.is_air(p.step(face)) && tables.full_face(state, face) {
                        let vine = tables.data.with(tables.blocks.vine, FACES[opposite(face)], "true");
                        region.set(p.step(face), vine);
                    }
                }
            }
            if setup.overgrown {
                self.sprout(works, random, p);
            }
        }
    }
}

// --- Temples

/// The footprint lies entirely above the sea and the biome is right.
fn temple_ground(site: &Site<'_>, width: i32, depth: i32) -> bool {
    let corner = site.corner(0);
    let corners = site.corners(RAW_SURFACE, corner.x, corner.z, width, depth);
    corners.into_iter().all(|y| y >= SEA_LEVEL) && site.suits_center(RAW_SURFACE)
}

struct Sandstone {
    shell: Drawing,
    trim: Drawing,
    vault: Drawing,
    cellar: Drawing,
    floor: Drawing,
    sandstone: u16,
    sand: u16,
    suspicious: u16,
}

struct Pyramid(Arc<Sandstone>);

struct PyramidPart(Arc<Sandstone>, usize);

const PYRAMID_TOWERS: &str = "
0 0 0 4 9 4 sandstone air; 1 10 1 3 10 3 sandstone; 2 10 0 sandstone_stairs[facing=north]
2 10 4 sandstone_stairs[facing=south]; 0 10 2 sandstone_stairs[facing=east]; 4 10 2 sandstone_stairs[facing=west]
16 0 0 20 9 4 sandstone air; 17 10 1 19 10 3 sandstone; 18 10 0 sandstone_stairs[facing=north]
18 10 4 sandstone_stairs[facing=south]; 16 10 2 sandstone_stairs[facing=east]; 20 10 2 sandstone_stairs[facing=west]
8 0 0 12 4 4 sandstone air; 9 1 0 11 3 4 air
9 1 1 cut_sandstone; 9 2 1 cut_sandstone; 9 3 1 cut_sandstone; 10 3 1 cut_sandstone
11 3 1 cut_sandstone; 11 2 1 cut_sandstone; 11 1 1 cut_sandstone
4 1 1 8 3 3 sandstone air; 4 1 2 8 2 2 air; 12 1 1 16 3 3 sandstone air; 12 1 2 16 2 2 air
5 4 5 15 4 15 sandstone; 9 4 9 11 4 11 air
8 1 8 8 3 8 cut_sandstone; 12 1 8 12 3 8 cut_sandstone; 8 1 12 8 3 12 cut_sandstone; 12 1 12 12 3 12 cut_sandstone
1 1 5 4 4 11 sandstone; 16 1 5 19 4 11 sandstone; 6 7 9 6 7 11 sandstone; 14 7 9 14 7 11 sandstone
5 5 9 5 7 11 cut_sandstone; 15 5 9 15 7 11 cut_sandstone
5 5 10 air; 5 6 10 air; 6 6 10 air; 15 5 10 air; 15 6 10 air; 14 6 10 air
2 4 4 2 6 4 air; 18 4 4 18 6 4 air
2 4 5 sandstone_stairs[facing=north]; 2 3 4 sandstone_stairs[facing=north]
18 4 5 sandstone_stairs[facing=north]; 18 3 4 sandstone_stairs[facing=north]
1 1 3 2 2 3 sandstone; 18 1 3 19 2 3 sandstone; 1 1 2 sandstone; 19 1 2 sandstone
1 2 2 sandstone_slab; 19 2 2 sandstone_slab
2 1 2 sandstone_stairs[facing=west]; 18 1 2 sandstone_stairs[facing=east]
4 3 5 4 3 17 sandstone; 16 3 5 16 3 17 sandstone; 3 1 5 4 2 16 air; 15 1 5 16 2 16 air
";

const PYRAMID_VAULT: &str = "
8 4 0 12 6 0 cut_sandstone; 8 6 0 air; 12 6 0 air; 9 5 0 orange_terracotta; 10 5 0 chiseled_sandstone
11 5 0 orange_terracotta
8 -14 8 12 -11 12 cut_sandstone; 8 -10 8 12 -10 12 chiseled_sandstone; 8 -9 8 12 -9 12 cut_sandstone
8 -8 8 12 -1 12 sandstone; 9 -11 9 11 -1 11 air; 10 -11 10 stone_pressure_plate; 9 -13 9 11 -13 11 tnt air
8 -11 10 air; 8 -10 10 air; 7 -10 10 chiseled_sandstone; 7 -11 10 cut_sandstone
12 -11 10 air; 12 -10 10 air; 13 -10 10 chiseled_sandstone; 13 -11 10 cut_sandstone
10 -11 8 air; 10 -10 8 air; 10 -10 7 chiseled_sandstone; 10 -11 7 cut_sandstone
10 -11 12 air; 10 -10 12 air; 10 -10 13 chiseled_sandstone; 10 -11 13 cut_sandstone
";

/// Buried room below the pyramid, its center is at 16, -4, 13.
const PYRAMID_CELLAR: &str = "
~13 -3 10 13 -3 15 cut_sandstone; ~19 -3 10 19 -3 15 cut_sandstone
~13 -3 10 19 -3 11 cut_sandstone; ~13 -3 16 19 -3 16 cut_sandstone
~13 -2 10 13 -2 15 chiseled_sandstone; ~19 -2 10 19 -2 15 chiseled_sandstone
~13 -2 10 19 -2 11 chiseled_sandstone; ~13 -2 16 19 -2 16 chiseled_sandstone
~13 -1 10 13 -1 15 cut_sandstone; ~19 -1 10 19 -1 15 cut_sandstone
~13 -1 10 19 -1 11 cut_sandstone; ~13 -1 16 19 -1 16 cut_sandstone
";

const PYRAMID_FLOOR: &str = "
16 -4 13 blue_terracotta; 17 -4 12 orange_terracotta; 17 -4 14 orange_terracotta; 15 -4 12 orange_terracotta
15 -4 14 orange_terracotta; 18 -4 13 orange_terracotta; 14 -4 13 orange_terracotta; 16 -4 15 orange_terracotta
16 -4 11 orange_terracotta; 19 -4 13 orange_terracotta; 20 -3 13 cut_sandstone; 20 -2 13 chiseled_sandstone
13 -4 13 orange_terracotta; 12 -3 13 cut_sandstone; 12 -2 13 chiseled_sandstone; 16 -4 16 orange_terracotta
16 -4 10 orange_terracotta; 16 -3 9 cut_sandstone; 16 -2 9 chiseled_sandstone
";

impl Sandstone {
    fn new(data: &GameData) -> Result<Self> {
        use std::fmt::Write;
        let mut shell = String::from("0 -4 0 20 0 20 sandstone;");
        for i in 1..=9 {
            _ = write!(shell, "{i} {i} {i} {0} {i} {0} sandstone;", 20 - i);
            _ = write!(shell, "{0} {i} {0} {1} {i} {1} air;", i + 1, 19 - i);
        }
        let mut trim = PYRAMID_TOWERS.to_owned();
        for z in (5..=17).step_by(2) {
            for x in [4, 16] {
                _ = write!(trim, "{x} 1 {z} cut_sandstone; {x} 2 {z} chiseled_sandstone;");
            }
        }
        for (x, z) in [(10, 7), (10, 8), (9, 9), (11, 9), (8, 10), (12, 10), (7, 10), (13, 10), (9, 11), (11, 11)] {
            _ = write!(trim, "{x} 0 {z} orange_terracotta;");
        }
        trim += "10 0 12 orange_terracotta; 10 0 13 orange_terracotta; 10 0 10 blue_terracotta;";
        // Pattern on the outer walls of the towers: rim and middle per height
        const ROWS: [[&str; 2]; 7] = [
            ["cut_sandstone", "orange_terracotta"],
            ["cut_sandstone", "orange_terracotta"],
            ["orange_terracotta", "chiseled_sandstone"],
            ["cut_sandstone", "orange_terracotta"],
            ["orange_terracotta", "chiseled_sandstone"],
            ["orange_terracotta", "orange_terracotta"],
            ["cut_sandstone", "cut_sandstone"],
        ];
        for x in [0, 20] {
            for (y, [rim, middle]) in (2..).zip(ROWS) {
                _ = write!(trim, "{x} {y} 1 {rim}; {x} {y} 2 {middle}; {x} {y} 3 {rim};");
            }
        }
        for x in [2, 18] {
            for (y, [rim, middle]) in (2..).zip(ROWS) {
                _ = write!(trim, "{} {y} 0 {rim}; {x} {y} 0 {middle}; {} {y} 0 {rim};", x - 1, x + 1);
            }
        }
        Ok(Self {
            shell: Drawing::parse(data, &shell)?,
            trim: Drawing::parse(data, &trim)?,
            vault: Drawing::parse(data, PYRAMID_VAULT)?,
            cellar: Drawing::parse(data, PYRAMID_CELLAR)?,
            floor: Drawing::parse(data, PYRAMID_FLOOR)?,
            sandstone: state(data, "sandstone")?,
            sand: state(data, "sand")?,
            suspicious: state(data, "suspicious_sand")?,
        })
    }
}

impl Plan for Pyramid {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        if !temple_ground(site, 21, 21) {
            return Vec::new();
        }
        let facing = *site.random.pick(&HORIZONTAL);
        let bounds = facing_box(site.corner(64), facing, [21, 15, 21]);
        vec![Piece::new(bounds, PyramidPart(self.0.clone(), facing))]
    }
}

impl Part for PyramidPart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let parts = &*self.0;
        random.below(3);
        let sunk = works.first.clone().below(3);
        let bounds = works.bounds.at_height(works.lowest_ground() - sunk);
        let mut frame = Frame::new(works, bounds, Some(self.1));
        frame.draw(&parts.shell, random);
        for (x, z) in (0..21).flat_map(|x| (0..21).map(move |z| (x, z))) {
            frame.pillar_down(parts.sandstone, x, -5, z);
        }
        frame.draw(&parts.trim, random);
        frame.draw(&parts.vault, random);
        for (x, z) in [(10, 8), (12, 10), (10, 12), (8, 10)] {
            frame.chest(random, x, -11, z, "chests/desert_pyramid");
        }

        // Stairs to the basement, filled in
        let west = frame.works.region.tables.data.with(parts.stairs(frame.works), "facing", "west");
        for i in 0..3 {
            frame.set(west, 13 + i, -1 - i, 17);
        }
        let variant = frame.works.region.random.coin();
        let (sand, stone) = (parts.sand, parts.sandstone);
        let pair = if variant { [sand, stone] } else { [stone, sand] };
        for x in 12..=16 {
            frame.set(sand, x, 0, 17);
        }
        for (state, x, y) in
            [(sand, 14, -1), (pair[0], 15, -1), (pair[1], 16, -1), (sand, 15, -2), (stone, 16, -2), (sand, 16, -3)]
        {
            frame.set(state, x, y, 17);
        }

        frame.draw(&parts.cellar, random);
        for (x, z) in (14..=18).flat_map(|x| (11..=15).map(move |z| (x, z))) {
            let solid = frame.works.region.random.f32() < 0.33;
            frame.set(if solid { stone } else { sand }, x, 0, z);
        }
        frame.draw(&parts.floor, random);

        // Some things lie hidden under the sand.
        let mut places: Vec<BlockPos> = Vec::new();
        for y in -3..=-1 {
            places.extend((14..=18).flat_map(|x| (11..=15).map(move |z| (x, z))).map(|(x, z)| frame.at(x, y, z)));
        }
        for (x, z) in [(19, 13), (13, 13), (16, 16), (16, 10)] {
            places.extend([-3, -2].map(|y| frame.at(x, y, z)));
        }
        places.sort_by_key(|p| (p.y, p.z, p.x));
        places.dedup();
        let seeds = Random::linear(works.region.seed).positional();
        let frame = Frame::new(works, bounds, Some(self.1));
        let roof = frame.at(14, 0, 11);
        let mut choice = seeds.at(roof.x, roof.y, roof.z);
        let x = choice.between(14, 18);
        let roof = frame.at(x, 0, choice.between(11, 15));
        parts.hide(works, roof);
        let center = bounds.center();
        let mut choice = seeds.at(center.x, center.y, center.z);
        choice.shuffle(&mut places);
        let hidden = 5 + choice.below(3) as usize;
        for (i, p) in places.into_iter().enumerate() {
            if i < hidden {
                parts.hide(works, p);
            } else if works.clip.contains(p) {
                works.region.set(p, sand);
            }
        }
    }
}

impl Sandstone {
    fn stairs(&self, works: &Works<'_, '_>) -> u16 {
        works.region.tables.data.parse_state("sandstone_stairs").unwrap_or(self.sandstone)
    }

    fn hide(&self, works: &mut Works<'_, '_>, p: BlockPos) {
        if works.clip.contains(p) {
            works.region.set(p, self.suspicious);
            let packed =
                (i64::from(p.x) & 0x3FF_FFFF) << 38 | (i64::from(p.z) & 0x3FF_FFFF) << 12 | i64::from(p.y) & 0xFFF;
            works.region.furnish(p, sealed("brushable_block", "archaeology/desert_pyramid", packed));
        }
    }
}

struct TempleParts {
    walls: Drawing,
    traps: Drawing,
    second_trap: Drawing,
    before_chest: Drawing,
    puzzle: Drawing,
    dispensers: [u16; 2],
}

struct Temple(Arc<TempleParts>);

struct TemplePart(Arc<TempleParts>, usize);

const TEMPLE_WALLS: &str = "
0 -4 0 11 0 14 %; 2 1 2 9 2 2 %; 2 1 12 9 2 12 %; 2 1 3 2 2 11 %; 9 1 3 9 2 11 %
1 3 1 10 6 1 %; 1 3 13 10 6 13 %; 1 3 2 1 6 12 %; 10 3 2 10 6 12 %; 2 3 2 9 3 12 %; 2 6 2 9 6 12 %
3 7 3 8 7 11 %; 4 8 4 7 8 10 %
3 1 3 8 2 11 air; 4 3 6 7 3 9 air; 2 4 2 9 5 12 air; 4 6 5 7 6 9 air; 5 7 6 6 7 8 air
5 1 2 6 2 2 air; 5 2 12 6 2 12 air; 5 5 1 6 5 1 air; 5 5 13 6 5 13 air
1 5 5 air; 10 5 5 air; 1 5 9 air; 10 5 9 air
2 4 0 2 5 0 %; 4 4 0 4 5 0 %; 7 4 0 7 5 0 %; 9 4 0 9 5 0 %
2 4 14 2 5 14 %; 4 4 14 4 5 14 %; 7 4 14 7 5 14 %; 9 4 14 9 5 14 %
5 6 0 6 6 0 %
0 4 2 0 5 2 %; 0 4 4 0 5 4 %; 0 4 6 0 5 6 %; 0 4 8 0 5 8 %; 0 4 10 0 5 10 %; 0 4 12 0 5 12 %; 0 6 5 %; 0 6 9 %
11 4 2 11 5 2 %; 11 4 4 11 5 4 %; 11 4 6 11 5 6 %; 11 4 8 11 5 8 %; 11 4 10 11 5 10 %; 11 4 12 11 5 12 %
11 6 5 %; 11 6 9 %
2 7 2 2 9 2 %; 9 7 2 9 9 2 %; 2 7 12 2 9 12 %; 9 7 12 9 9 12 %
4 9 4 %; 7 9 4 %; 4 9 10 %; 7 9 10 %; 5 9 7 6 9 7 %
5 9 6 cobblestone_stairs[facing=north]; 6 9 6 cobblestone_stairs[facing=north]
5 9 8 cobblestone_stairs[facing=south]; 6 9 8 cobblestone_stairs[facing=south]
4 0 0 7 0 0 cobblestone_stairs[facing=north]
4 1 8 cobblestone_stairs[facing=north]; 4 2 9 cobblestone_stairs[facing=north]
4 3 10 cobblestone_stairs[facing=north]; 7 1 8 cobblestone_stairs[facing=north]
7 2 9 cobblestone_stairs[facing=north]; 7 3 10 cobblestone_stairs[facing=north]
4 1 9 %; 7 1 9 %; 4 1 10 7 2 10 %; 5 4 5 6 4 5 %
4 4 5 cobblestone_stairs[facing=east]; 7 4 5 cobblestone_stairs[facing=west]
5 0 6 6 0 6 cobblestone_stairs[facing=south]; 5 0 7 6 0 9 air
5 -1 7 6 -1 7 cobblestone_stairs[facing=south]; 5 -1 8 6 -1 10 air
5 -2 8 6 -2 8 cobblestone_stairs[facing=south]; 5 -2 9 6 -2 11 air
5 -3 9 6 -3 9 cobblestone_stairs[facing=south]; 5 -3 10 6 -3 12 air
1 -3 12 10 -1 13 air; 1 -3 1 3 -1 13 air; 1 -3 1 9 -1 5 air
1 -3 1 1 -2 1 %; 1 -3 3 1 -2 3 %; 1 -3 5 1 -2 5 %; 1 -3 7 1 -2 7 %; 1 -3 9 1 -2 9 %; 1 -3 11 1 -2 11 %
1 -3 13 1 -2 13 %
1 -1 2 3 -1 2 %; 1 -1 4 3 -1 4 %; 1 -1 6 3 -1 6 %; 1 -1 8 3 -1 8 %; 1 -1 10 3 -1 10 %; 1 -1 12 3 -1 12 %
2 -2 1 5 -2 1 %; 7 -2 1 9 -2 1 %; 6 -3 1 %; 6 -1 1 %
";

const TEMPLE_TRAPS: &str = "
1 -3 8 tripwire_hook[facing=east,attached=true]; 4 -3 8 tripwire_hook[facing=west,attached=true]
2 -3 8 3 -3 8 tripwire[east=true,west=true,attached=true]
5 -3 7 redstone_wire[north=side,south=side]; 5 -3 6 redstone_wire[north=side,south=side]
5 -3 5 redstone_wire[north=side,south=side]; 5 -3 4 redstone_wire[north=side,south=side]
5 -3 3 redstone_wire[north=side,south=side]; 5 -3 2 redstone_wire[north=side,south=side]
5 -3 1 redstone_wire[north=side,west=side]; 4 -3 1 redstone_wire[east=side,west=side]; 3 -3 1 mossy_cobblestone
";

const TEMPLE_SECOND_TRAP: &str = "
3 -2 2 vine[south=true]
7 -3 1 tripwire_hook[facing=north,attached=true]; 7 -3 5 tripwire_hook[facing=south,attached=true]
7 -3 2 7 -3 4 tripwire[north=true,south=true,attached=true]
8 -3 6 redstone_wire[east=side,west=side]; 9 -3 6 redstone_wire[west=side,south=side]
9 -3 5 redstone_wire[north=side,south=up]; 9 -3 4 mossy_cobblestone; 9 -2 4 redstone_wire[north=side,south=side]
";

const TEMPLE_PUZZLE: &str = "
9 -3 2 mossy_cobblestone; 8 -3 1 mossy_cobblestone; 4 -3 5 mossy_cobblestone; 5 -2 5 mossy_cobblestone
5 -1 5 mossy_cobblestone; 6 -3 5 mossy_cobblestone; 7 -2 5 mossy_cobblestone; 7 -1 5 mossy_cobblestone
8 -3 5 mossy_cobblestone; 9 -1 1 9 -1 5 %; 8 -3 8 10 -1 10 air; 8 -2 11 10 -2 11 chiseled_stone_bricks
8 -2 12 10 -2 12 lever[facing=north,face=wall]; 8 -3 8 8 -3 10 %; 10 -3 8 10 -3 10 %; 10 -2 9 mossy_cobblestone
8 -2 9 8 -2 10 redstone_wire[north=side,south=side]
10 -1 9 redstone_wire[north=side,south=side,east=side,west=side]
9 -2 8 sticky_piston[facing=up]; 10 -2 8 sticky_piston[facing=west]; 10 -1 8 sticky_piston[facing=west]
10 -2 10 repeater[facing=north]
";

impl TempleParts {
    fn new(data: &GameData) -> Result<Self> {
        Ok(Self {
            walls: Drawing::parse(data, TEMPLE_WALLS)?,
            traps: Drawing::parse(data, TEMPLE_TRAPS)?,
            second_trap: Drawing::parse(data, TEMPLE_SECOND_TRAP)?,
            before_chest: Drawing::parse(data, "8 -1 3 vine[east=true]; 8 -2 3 vine[east=true]")?,
            puzzle: Drawing::parse(data, TEMPLE_PUZZLE)?,
            dispensers: [state(data, "dispenser[facing=north]")?, state(data, "dispenser[facing=west]")?],
        })
    }
}

impl Plan for Temple {
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece> {
        if !temple_ground(site, 12, 15) {
            return Vec::new();
        }
        let facing = *site.random.pick(&HORIZONTAL);
        let bounds = facing_box(site.corner(64), facing, [12, 10, 15]);
        vec![Piece::new(bounds, TemplePart(self.0.clone(), facing))]
    }
}

impl Part for TemplePart {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random) {
        let bounds = works.bounds.at_height(works.mean_ground());
        let mut frame = Frame::new(works, bounds, Some(self.1));
        let parts = &*self.0;
        frame.draw(&parts.walls, random);
        frame.draw(&parts.traps, random);
        frame.dispenser(random, parts.dispensers[0], 3, -2, 1, "chests/jungle_temple_dispenser");
        frame.draw(&parts.second_trap, random);
        frame.dispenser(random, parts.dispensers[1], 9, -2, 3, "chests/jungle_temple_dispenser");
        frame.draw(&parts.before_chest, random);
        frame.chest(random, 8, -3, 3, "chests/jungle_temple");
        frame.draw(&parts.puzzle, random);
        frame.chest(random, 9, -3, 10, "chests/jungle_temple");
    }
}
