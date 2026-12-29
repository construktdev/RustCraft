//! Structures: where they begin, which pieces they consist of and how they get into the chunks.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use rc_data::GameData;
use rc_protocol::BlockPos;
use rustc_hash::FxHashMap;
use serde_json::Value;

use super::biome_set;
use super::cells::Bounds;
use super::climate::BiomeSet;
use super::feature::Library;
use super::noise::Volume;
use super::placement::height_map;
use super::proto::RAW_SURFACE;
use super::random::{Random, origin_random, salted_random};
use super::region::Region;
use super::template::Template;
use super::terrain::World;
use super::values::{field, float_or, int, int_or, list, text};
use super::{MIN_Y, jigsaw, relic};
use crate::dim::Dim;

type Result<T> = std::result::Result<T, String>;

/// A structure reaches at most this far beyond its origin chunk.
const REACH: i32 = 8;
/// The cache remembers this many chunks.
const MAX_KNOWN: usize = 1 << 13;
/// Steps of the decoration in which structures can be created
pub const STEPS: [&str; 11] = [
    "raw_generation",
    "lakes",
    "local_modifications",
    "underground_structures",
    "surface_structures",
    "strongholds",
    "underground_ores",
    "underground_decoration",
    "fluid_springs",
    "vegetal_decoration",
    "top_layer_modification",
];

/// How the terrain adapts to a structure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    None,
    Bury,
    Thin,
    Box,
    Encapsulate,
}

/// Connection of two pieces that the terrain nestles up to.
pub type Junction = BlockPos;

/// A piece that can be placed in every chunk it touches.
pub trait Part: Send + Sync {
    fn place(&self, works: &mut Works<'_, '_>, random: &mut Random);
}

pub struct Piece {
    pub bounds: Bounds,
    /// Floor height above the lower edge. `None` for pieces that follow the terrain themselves.
    pub ground: Option<i32>,
    pub junctions: Vec<Junction>,
    pub part: Box<dyn Part>,
}

impl Piece {
    pub fn new(bounds: Bounds, part: impl Part + 'static) -> Self {
        Self { bounds, ground: Some(0), junctions: Vec::new(), part: Box::new(part) }
    }
}

/// A structure at its position.
pub struct Start {
    pub kind: usize,
    pub x: i32,
    pub z: i32,
    pub pieces: Vec<Piece>,
    pub bounds: Bounds,
}

/// Construction site: the window of the world in which a piece is currently being created.
pub struct Works<'w, 'r> {
    pub region: &'w mut Region<'r>,
    pub world: &'w World,
    /// Building is only allowed here.
    pub clip: Bounds,
    pub bounds: Bounds,
    pub reference: BlockPos,
    /// Origin chunk of the structure
    pub source: (i32, i32),
    /// The random source with which the origin chunk begins this structure
    pub first: Random,
}

impl Works<'_, '_> {
    /// Height of the terrain before decoration.
    pub fn raw_height(&self, map: usize, x: i32, z: i32) -> i32 {
        if self.region.reaches(BlockPos::new(x, 0, z)) {
            self.region.height(map, x, z)
        } else {
            self.world.floor(map, x, z)
        }
    }

    pub fn at_source(&self) -> bool {
        (self.region.x, self.region.z) == self.source
    }

    /// Mean height below the part of the structure that lies in the origin chunk.
    pub fn mean_ground(&self) -> i32 {
        let Bounds { min, max } = self.bounds;
        let (x, z) = (self.source.0 * 16, self.source.1 * 16);
        let (mut sum, mut count) = (0, 0);
        for z in min.z.max(z)..=max.z.min(z + 15) {
            for x in min.x.max(x)..=max.x.min(x + 15) {
                sum += self.raw_height(RAW_SURFACE, x, z);
                count += 1;
            }
        }
        sum / count.max(1)
    }

    pub fn lowest_ground(&self) -> i32 {
        let Bounds { min, max } = self.bounds;
        let columns = (min.z..=max.z).flat_map(|z| (min.x..=max.x).map(move |x| (x, z)));
        columns.map(|(x, z)| self.raw_height(RAW_SURFACE, x, z)).min().unwrap_or(MIN_Y)
    }
}

/// The chunk in which a structure should begin.
pub struct Site<'a> {
    pub world: &'a World,
    pub random: Random,
    pub x: i32,
    pub z: i32,
    home: BiomeSet,
}

impl Site<'_> {
    /// Does the biome at this position suit the structure?
    pub fn suits(&self, p: BlockPos) -> bool {
        self.home.contains(self.biome(p))
    }

    pub fn biome(&self, p: BlockPos) -> u8 {
        self.world.biome_near(p)
    }

    pub const fn corner(&self, y: i32) -> BlockPos {
        BlockPos::new(self.x * 16, y, self.z * 16)
    }

    /// Topmost block in the middle of the chunk, if the biome is right there.
    pub fn suits_center(&self, map: usize) -> bool {
        let (x, z) = (self.x * 16 + 8, self.z * 16 + 8);
        self.suits(BlockPos::new(x, self.world.floor(map, x, z) - 1, z))
    }

    /// Topmost blocks at the corners of an area.
    pub fn corners(&self, map: usize, x: i32, z: i32, width: i32, depth: i32) -> [i32; 4] {
        [(0, 0), (0, depth), (width, 0), (width, depth)].map(|(dx, dz)| self.world.floor(map, x + dx, z + dz) - 1)
    }
}

/// Blueprint of a kind of structure.
pub trait Plan: Send + Sync {
    /// Plans the structure for this chunk. Empty if it does not fit here.
    fn design(&self, site: &mut Site<'_>) -> Vec<Piece>;
}

pub struct Kind {
    pub name: &'static str,
    pub step: usize,
    /// Sequence number among the structures of the same step
    pub index: i64,
    pub fit: Fit,
    biomes: BiomeSet,
    /// Missing for structures that do not exist in this dimension.
    plan: Option<Box<dyn Plan>>,
    /// Do special rules apply here for what appears? And only in the pieces themselves?
    rules: Option<bool>,
}

/// Rarity: every grid cell is only used with this probability.
enum Rarity {
    Salted,
    Outpost,
    Treasure,
    Shaft,
}

enum Spread {
    Grid { spacing: i32, room: i32, triangular: bool },
    Rings(Rings),
}

struct Rings {
    distance: i32,
    spread: i32,
    count: i32,
    preferred: BiomeSet,
    /// Preliminary position and the source with which a suitable biome is searched for
    drafts: OnceLock<Vec<(i32, i32, Random)>>,
    places: Mutex<FxHashMap<usize, (i32, i32)>>,
}

impl Rings {
    fn draft(&self, seed: i64) -> Vec<(i32, i32, Random)> {
        use std::f64::consts::TAU;
        let mut random = Random::linear(seed);
        let mut angle = random.f64() * std::f64::consts::PI * 2.0;
        let (mut spread, mut within, mut circle) = (self.spread, 0, 0);
        let mut out = Vec::new();
        for i in 0..self.count {
            let base = f64::from(4 * self.distance + self.distance * circle * 6);
            let far = base + (random.f64() - 0.5) * (f64::from(self.distance) * 2.5);
            let [x, z] = [angle.cos(), angle.sin()].map(|part| (part * far + 0.5).floor() as i32);
            out.push((x, z, random.fork()));
            angle += TAU / f64::from(spread);
            within += 1;
            if within == spread {
                circle += 1;
                within = 0;
                spread += 2 * spread / (circle + 1);
                spread = spread.min(self.count - i);
                angle += random.f64() * std::f64::consts::PI * 2.0;
            }
        }
        out
    }

    /// Does one of the structures begin in this chunk? The search for the biome is expensive and
    /// therefore only runs for those that can lie nearby.
    fn contain(&self, world: &World, x: i32, z: i32) -> bool {
        const SEARCH: i32 = 8;
        let drafts = self.drafts.get_or_init(|| self.draft(world.seed));
        drafts.iter().enumerate().any(|(i, (dx, dz, random))| {
            (dx - x).abs() <= SEARCH && (dz - z).abs() <= SEARCH && {
                let place = || self.search(world, *dx, *dz, random.clone());
                *self.places.lock().entry(i).or_insert_with(place) == (x, z)
            }
        })
    }

    fn search(&self, world: &World, x: i32, z: i32, mut random: Random) -> (i32, i32) {
        const RADIUS: i32 = 28;
        const WIDTH: i32 = RADIUS * 2 + 1;
        let (left, top) = (x * 4 + 2 - RADIUS, z * 4 + 2 - RADIUS);
        let biomes = world.biome_plane(left, top, WIDTH);
        let mut best = (x, z);
        let mut found = 0;
        for (i, biome) in biomes.iter().enumerate() {
            if self.preferred.contains(*biome) {
                if found == 0 || random.below(found + 1) == 0 {
                    best = ((left + i as i32 % WIDTH) >> 2, (top + i as i32 / WIDTH) >> 2);
                }
                found += 1;
            }
        }
        best
    }
}

/// Structures that share the same places.
struct Family {
    members: Vec<(usize, i32)>,
    spread: Spread,
    salt: i32,
    rarity: Option<(Rarity, f32)>,
    /// Distance in chunks to another set
    avoids: Option<(usize, i32)>,
    /// Block in the chunk that maps point to
    offset: (i32, i32),
}

impl Family {
    fn parse(data: &GameData, json: &Value, kinds: &[Kind], names: &[&str]) -> Result<Self> {
        let placement = field(json, "placement")?;
        let members = list(json, "structures")?.iter().map(|entry| {
            let name = rc_data::short(text(entry, "structure")?);
            let kind = kinds.iter().position(|kind| kind.name == name);
            Ok((kind.ok_or_else(|| format!("Unknown structure {name}"))?, int(entry, "weight")?))
        });
        let spread = match super::values::kind(placement)? {
            "random_spread" => {
                let spacing = int(placement, "spacing")?;
                let triangular = placement["spread_type"].as_str() == Some("triangular");
                Spread::Grid { spacing, room: spacing - int(placement, "separation")?, triangular }
            }
            "concentric_rings" => Spread::Rings(Rings {
                distance: int(placement, "distance")?,
                spread: int(placement, "spread")?,
                count: int(placement, "count")?,
                preferred: biome_set(data, field(placement, "preferred_biomes")?)?,
                drafts: OnceLock::new(),
                places: Mutex::default(),
            }),
            other => return Err(format!("Unknown spread {other}")),
        };
        let rarity = match placement["frequency_reduction_method"].as_str() {
            None | Some("default") => Rarity::Salted,
            Some("legacy_type_1") => Rarity::Outpost,
            Some("legacy_type_2") => Rarity::Treasure,
            Some("legacy_type_3") => Rarity::Shaft,
            Some(other) => return Err(format!("Unknown rarity {other}")),
        };
        let frequency = float_or(placement, "frequency", 1.0);
        let avoids = match placement.get("exclusion_zone") {
            None => None,
            Some(zone) => {
                let other = rc_data::short(text(zone, "other_set")?);
                let other = names.iter().position(|name| *name == other).ok_or("Unknown structure set")?;
                Some((other, int(zone, "chunk_count")?))
            }
        };
        Ok(Self {
            members: members.collect::<Result<_>>()?,
            spread,
            salt: int_or(placement, "salt", 0),
            rarity: (frequency < 1.0).then_some((rarity, frequency)),
            avoids,
            offset: {
                let part = |i: usize| placement["locate_offset"][i].as_i64().unwrap_or(0) as i32;
                (part(0), part(2))
            },
        })
    }

    /// The only chunk of a grid cell in which something can begin.
    fn place_in(&self, seed: i64, cx: i32, cz: i32, spacing: i32, room: i32, triangular: bool) -> (i32, i32) {
        let mut random = salted_random(seed, cx, cz, self.salt);
        let mut roll = || match triangular {
            true => (random.below(room) + random.below(room)) / 2,
            false => random.below(room),
        };
        (cx * spacing + roll(), cz * spacing + roll())
    }

    fn starts_at(&self, families: &[Self], world: &World, x: i32, z: i32) -> bool {
        let seed = world.seed;
        let placed = match &self.spread {
            Spread::Grid { spacing, room, triangular } => {
                let (cx, cz) = (x.div_euclid(*spacing), z.div_euclid(*spacing));
                self.place_in(seed, cx, cz, *spacing, *room, *triangular) == (x, z)
            }
            Spread::Rings(rings) => rings.contain(world, x, z),
        };
        placed
            && self.rarity.as_ref().is_none_or(|(rarity, chance)| match rarity {
                Rarity::Salted => salted_random(seed, self.salt, x, z).f32() < *chance,
                Rarity::Treasure => salted_random(seed, x, z, 10_387_320).f32() < *chance,
                Rarity::Shaft => origin_random(seed, x, z).f64() < f64::from(*chance),
                Rarity::Outpost => {
                    let mut random = Random::linear(i64::from(x >> 4 ^ (z >> 4) << 4) ^ seed);
                    random.int();
                    random.below((1.0 / chance) as i32) == 0
                }
            })
            && self.avoids.is_none_or(|(other, range)| {
                let near = (-range..=range).flat_map(|dx| (-range..=range).map(move |dz| (x + dx, z + dz)));
                !near.into_iter().any(|(x, z)| families[other].starts_at(families, world, x, z))
            })
    }
}

/// Area of a structure with residents of its own
pub struct Zone {
    pub structure: &'static str,
    pub bounds: Bounds,
}

type Known = Arc<OnceLock<Vec<Arc<Start>>>>;

pub struct Structures {
    pub kinds: Vec<Kind>,
    families: Vec<Family>,
    known: Mutex<FxHashMap<(i32, i32), Known>>,
}

impl Structures {
    pub fn new(library: &mut Library<'_>, possible: BiomeSet) -> Result<Self> {
        let data = library.data;
        let rules = library.rules;
        let section = |name: &str| rules.get(name).ok_or_else(|| format!("worldgen/{name} is missing"));
        let mut counts = [0; STEPS.len()];
        let mut kinds = Vec::new();
        // The names outlive the rules.
        let names = data.worldgen.entries.get("structure").into_iter().flatten().map(|(name, _)| &**name);
        for (name, json) in names.zip(section("structure")?.values()) {
            let step = text(json, "step")?;
            let step = STEPS.iter().position(|s| *s == step).ok_or_else(|| format!("Unknown step {step}"))?;
            let fit = match json["terrain_adaptation"].as_str() {
                None | Some("none") => Fit::None,
                Some("bury") => Fit::Bury,
                Some("beard_thin") => Fit::Thin,
                Some("beard_box") => Fit::Box,
                Some("encapsulate") => Fit::Encapsulate,
                Some(other) => return Err(format!("Unknown adaptation {other}")),
            };
            let biomes = biome_set(data, field(json, "biomes")?)?;
            let plan = if biomes.0 & possible.0 == 0 { None } else { plan(library, json)? };
            let rules = json["spawn_overrides"].as_object().filter(|rules| !rules.is_empty());
            let rules = rules.map(|rules| rules.values().any(|rule| rule["bounding_box"] == "piece"));
            kinds.push(Kind { name, step, index: counts[step], fit, biomes, plan, rules });
            counts[step] += 1;
        }
        let families = section("structure_set")?;
        let names: Vec<&str> = families.keys().map(|name| &**name).collect();
        let families =
            families.values().map(|json| Family::parse(data, json, &kinds, &names)).collect::<Result<_>>()?;
        Ok(Self { kinds, families, known: Mutex::default() })
    }

    /// Structures that have their origin in this chunk.
    pub(super) fn begin(&self, world: &World, x: i32, z: i32) -> Vec<Arc<Start>> {
        let mut starts = Vec::new();
        for family in &self.families {
            starts.extend(self.raise(family, world, x, z).map(Arc::new));
        }
        starts
    }

    /// The structure of a family that begins in this chunk.
    fn raise(&self, family: &Family, world: &World, x: i32, z: i32) -> Option<Start> {
        let possible = family.members.iter().any(|(kind, _)| self.kinds[*kind].plan.is_some());
        if !possible || !family.starts_at(&self.families, world, x, z) {
            return None;
        }
        let mut options: Vec<(usize, i32)> = family.members.clone();
        let mut choice = origin_random(world.seed, x, z);
        while !options.is_empty() {
            let mut picked = 0;
            if family.members.len() > 1 {
                let mut at = choice.below(options.iter().map(|(_, weight)| weight).sum());
                picked = options
                    .iter()
                    .position(|(_, weight)| {
                        at -= weight;
                        at < 0
                    })
                    .unwrap_or(0);
            }
            let (kind, _) = options.remove(picked);
            if let Some(start) = self.build(world, kind, x, z) {
                return Some(start);
            }
        }
        None
    }

    /// Block position of a nearby structure of one of these kinds, at least `gap` chunks away.
    /// Remembers nothing on the way, since the search passes thousands of chunks. Takes up to a few
    /// seconds and ends early with `stop`.
    pub fn seek(
        &self,
        world: &World,
        goals: &[String],
        from: BlockPos,
        gap: i32,
        stop: &AtomicBool,
    ) -> Option<BlockPos> {
        /// Grid cells in each direction
        const RINGS: i32 = 100;
        let (x, z) = (from.x >> 4, from.z >> 4);
        let wanted = |kind: usize| goals.iter().any(|goal| goal == self.kinds[kind].name);
        let far = |(cx, cz): (i32, i32)| i64::from(cx - x).pow(2) + i64::from(cz - z).pow(2);
        let mut best: Option<(i64, BlockPos)> = None;
        for family in &self.families {
            if !family.members.iter().any(|(kind, _)| wanted(*kind) && self.kinds[*kind].plan.is_some()) {
                continue;
            }
            let found = match &family.spread {
                Spread::Grid { spacing, room, triangular } => {
                    let (cx, cz) = (x.div_euclid(*spacing), z.div_euclid(*spacing));
                    let hits = |place: &(i32, i32)| {
                        far(*place) >= i64::from(gap).pow(2)
                            && self.raise(family, world, place.0, place.1).is_some_and(|start| wanted(start.kind))
                    };
                    (0..=RINGS).take_while(|_| !stop.load(Ordering::Relaxed)).find_map(|ring| {
                        let edge = (-ring..=ring).flat_map(|dx| (-ring..=ring).map(move |dz| (dx, dz)));
                        let edge = edge.filter(|(dx, dz)| dx.abs().max(dz.abs()) == ring);
                        let mut places = edge.map(|(dx, dz)| {
                            family.place_in(world.seed, cx + dx, cz + dz, *spacing, *room, *triangular)
                        });
                        places.find(|place| !stop.load(Ordering::Relaxed) && hits(place))
                    })
                }
                Spread::Rings(rings) => {
                    let mut drafts: Vec<_> = rings.drafts.get_or_init(|| rings.draft(world.seed)).iter().collect();
                    drafts.sort_by_key(|(x, z, _)| far((*x, *z)));
                    let near = drafts.into_iter().take(3);
                    near.map(|(x, z, random)| rings.search(world, *x, *z, random.clone())).min_by_key(|at| far(*at))
                }
            };
            if let Some(at) = found.filter(|at| best.as_ref().is_none_or(|(distance, _)| far(*at) < *distance)) {
                best = Some((far(at), BlockPos::new(at.0 * 16 + family.offset.0, 0, at.1 * 16 + family.offset.1)));
            }
        }
        best.map(|(_, at)| at)
    }

    fn build(&self, world: &World, index: usize, x: i32, z: i32) -> Option<Start> {
        let kind = &self.kinds[index];
        let mut site = Site { world, random: origin_random(world.seed, x, z), x, z, home: kind.biomes };
        let pieces = kind.plan.as_ref()?.design(&mut site);
        let corners = pieces.iter().flat_map(|piece| [piece.bounds.min, piece.bounds.max]);
        let bounds = Bounds::around(corners)?;
        let bounds = if kind.fit == Fit::None { bounds } else { bounds.grown(12) };
        Some(Start { kind: index, x, z, pieces, bounds })
    }

    /// All structures that reach into this chunk.
    pub fn around(&self, world: &World, x: i32, z: i32) -> Vec<Arc<Start>> {
        let places = (-REACH..=REACH).flat_map(|dx| (-REACH..=REACH).map(move |dz| (x + dx, z + dz)));
        let cells: Vec<((i32, i32), Known)> = {
            let mut known = self.known.lock();
            if known.len() > MAX_KNOWN {
                known.clear();
            }
            places.map(|place| (place, known.entry(place).or_default().clone())).collect()
        };
        let mut out: Vec<Arc<Start>> = Vec::new();
        for ((sx, sz), cell) in cells {
            let starts = cell.get_or_init(|| self.begin(world, sx, sz));
            let touches = |start: &&Arc<Start>| {
                let Bounds { min, max } = start.bounds;
                max.x >= x * 16 && min.x <= x * 16 + 15 && max.z >= z * 16 && min.z <= z * 16 + 15
            };
            out.extend(starts.iter().filter(touches).cloned());
        }
        sort_like_hash_set(&mut out);
        out
    }

    /// Areas of this chunk in which a structure determines which creatures appear.
    pub fn zones(&self, world: &World, x: i32, z: i32) -> Vec<Zone> {
        let clip = chunk_clip(world.tables.dim, x, z);
        let mut zones = Vec::new();
        for start in self.around(world, x, z) {
            let kind = &self.kinds[start.kind];
            let Some(within) = kind.rules else { continue };
            let mut boxes = vec![start.bounds];
            if within {
                boxes = start.pieces.iter().map(|piece| piece.bounds).filter(|bounds| bounds.meets(&clip)).collect();
            }
            if kind.name == "fortress" {
                zones.push(Zone { structure: crate::chunk::HULL, bounds: start.bounds });
            }
            zones.extend(boxes.into_iter().map(|bounds| Zone { structure: kind.name, bounds }));
        }
        zones
    }

    pub fn forget(&self) {
        self.known.lock().clear();
    }
}

/// If structures of the same kind overlap, the order counts. The game keeps them in a hash table
/// with 32 slots that is read from back to front.
fn sort_like_hash_set(starts: &mut Vec<Arc<Start>>) {
    const SIZE: usize = 32;
    let mut order: Vec<(usize, usize, Arc<Start>)> = Vec::with_capacity(starts.len());
    for start in starts.drain(..) {
        let key = i64::from(start.x) & 0xFFFF_FFFF | i64::from(start.z) << 32;
        let taken = |slot: usize| order.iter().any(|(kind, at, _)| *kind == start.kind && *at == slot);
        let slot = if key == 0 {
            SIZE
        } else {
            let mixed = (key as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mixed = mixed ^ mixed >> 32;
            let first = (mixed ^ mixed >> 16) as usize % SIZE;
            (0..SIZE).map(|i| (first + i) % SIZE).find(|slot| !taken(*slot)).unwrap_or(first)
        };
        order.push((start.kind, slot, start));
    }
    order.sort_by_key(|(kind, slot, _)| (*kind, std::cmp::Reverse(*slot)));
    starts.extend(order.into_iter().map(|(_, _, start)| start));
}

fn plan<'a>(library: &mut Library<'a>, json: &'a Value) -> Result<Option<Box<dyn Plan>>> {
    Ok(Some(match super::values::kind(json)? {
        "jigsaw" => Box::new(jigsaw::Jigsaw::parse(library, json)?),
        kind => return relic::plan(library.data, kind, json),
    }))
}

impl Start {
    /// Places what lies of this structure in the middle chunk of the window.
    pub fn place(&self, world: &World, region: &mut Region<'_>, clip: Bounds, random: &mut Random, first: &Random) {
        let Some(piece) = self.pieces.first() else { return };
        let center = piece.bounds.center();
        let mut works = Works {
            region,
            world,
            clip,
            bounds: piece.bounds,
            reference: BlockPos::new(center.x, piece.bounds.min.y, center.z),
            source: (self.x, self.z),
            first: first.clone(),
        };
        for piece in &self.pieces {
            if piece.bounds.meets(&works.clip) {
                works.bounds = piece.bounds;
                piece.part.place(&mut works, random);
            }
        }
    }
}

/// Area in which a chunk places pieces of structures.
pub const fn chunk_clip(dim: Dim, x: i32, z: i32) -> Bounds {
    Bounds {
        min: BlockPos::new(x * 16, dim.min_y() + 1, z * 16),
        max: BlockPos::new(x * 16 + 15, dim.max_y() - 1, z * 16 + 15),
    }
}

// --- Templates that are only read when needed

pub struct Model {
    data: &'static GameData,
    name: Box<str>,
    template: OnceLock<Template>,
}

impl Model {
    pub fn new(data: &'static GameData, name: &str) -> Self {
        Self { data, name: rc_data::short(name).into(), template: OnceLock::new() }
    }

    pub fn get(&self) -> &Template {
        self.template.get_or_init(|| {
            // Some pools name templates that do not exist in the game at all. They stay empty.
            if !self.data.worldgen.templates.contains_key(&*self.name) {
                return Template::empty();
            }
            Template::load(self.data, &self.name).unwrap_or_else(|error| {
                eprintln!("Template not readable: {error}");
                Template::empty()
            })
        })
    }
}

/// Height map before decoration as structures use it.
pub fn raw_map(json: &Value, key: &str) -> Result<Option<usize>> {
    json.get(key).and_then(Value::as_str).map(height_map).transpose()
}

// --- Adaptation of the terrain

const KERNEL: i32 = 24;
const HALF: i32 = KERNEL / 2;

struct Rigid {
    bounds: Bounds,
    fit: Fit,
    ground: i32,
}

/// Addition to the density around the structures of a chunk.
pub struct Beard {
    rigid: Vec<Rigid>,
    junctions: Vec<Junction>,
    reach: Bounds,
}

impl Beard {
    pub fn new(structures: &Structures, starts: &[Arc<Start>], x: i32, z: i32) -> Option<Self> {
        let (x, z) = (x * 16, z * 16);
        let (mut rigid, mut junctions, mut corners) = (Vec::new(), Vec::new(), Vec::new());
        for start in starts {
            let fit = structures.kinds[start.kind].fit;
            if fit == Fit::None {
                continue;
            }
            for piece in &start.pieces {
                let Bounds { min, max } = piece.bounds;
                if max.x < x - 12 || min.x > x + 27 || max.z < z - 12 || min.z > z + 27 {
                    continue;
                }
                if let Some(ground) = piece.ground {
                    rigid.push(Rigid { bounds: piece.bounds, fit, ground });
                    corners.extend([min, max]);
                }
                let near = |p: &&Junction| p.x > x - 12 && p.z > z - 12 && p.x < x + 27 && p.z < z + 27;
                for junction in piece.junctions.iter().filter(near) {
                    junctions.push(*junction);
                    corners.push(*junction);
                }
            }
        }
        Some(Self { rigid, junctions, reach: Bounds::around(corners)?.grown(24) })
    }

    fn value(&self, x: i32, y: i32, z: i32) -> f32 {
        let mut sum = 0.0;
        for Rigid { bounds: Bounds { min, max }, fit, ground } in &self.rigid {
            let gap = |at: i32, min: i32, max: i32| (min - at).max(at - max).max(0);
            let (dx, dz) = (gap(x, min.x, max.x), gap(z, min.z, max.z));
            let floor = min.y + ground;
            sum += match fit {
                Fit::None => 0.0,
                Fit::Bury => bury(dx as f32, (y - floor) as f32 / 2.0, dz as f32),
                Fit::Thin => mound(dx, y - floor, dz, y - floor) * 0.8,
                Fit::Box => mound(dx, gap(y, floor, max.y), dz, y - floor) * 0.8,
                Fit::Encapsulate => {
                    let [dx, dy, dz] = [dx, gap(y, min.y, max.y), dz].map(|d| d as f32 / 2.0);
                    bury(dx, dy, dz) * 0.8
                }
            };
        }
        for junction in &self.junctions {
            let dy = y - junction.y;
            sum += mound(x - junction.x, dy, z - junction.z, dy) * 0.4;
        }
        sum
    }
}

fn bury(dx: f32, dy: f32, dz: f32) -> f32 {
    let far = dx * dx + dy * dy + dz * dz;
    if far >= 36.0 { 0.0 } else { 1.0 - far.sqrt() / 6.0 }
}

/// Hill below and hollow above the floor of a piece.
fn mound(dx: i32, dy: i32, dz: i32, above: i32) -> f32 {
    static KERNEL_VALUES: OnceLock<Vec<f32>> = OnceLock::new();
    let cell = [dz + HALF, dx + HALF, dy + HALF];
    if cell.iter().any(|c| !(0..KERNEL).contains(c)) {
        return 0.0;
    }
    let kernel = KERNEL_VALUES.get_or_init(|| {
        let value = |i: i32| {
            let [z, x, y] = [i / (KERNEL * KERNEL), i / KERNEL % KERNEL, i % KERNEL].map(|c| f64::from(c - HALF));
            let far = x * x + (y + 0.5) * (y + 0.5) + z * z;
            std::f64::consts::E.powf(-far / 16.0) as f32
        };
        (0..KERNEL * KERNEL * KERNEL).map(value).collect()
    });
    let height = above as f32 + 0.5;
    let far = (dx * dx) as f32 + height * height + (dz * dz) as f32;
    let slope = -height * quick_inverse_root(f64::from(far / 2.0)) as f32 / 2.0;
    slope * kernel[((cell[0] * KERNEL + cell[1]) * KERNEL + cell[2]) as usize]
}

/// Approximation of `1 / sqrt(x)` whose small errors are part of the terrain.
fn quick_inverse_root(x: f64) -> f64 {
    let guess = f64::from_bits((6_910_469_410_427_058_090 - (x.to_bits() as i64 >> 1)) as u64);
    guess * (1.5 - 0.5 * x * guess * guess)
}

impl super::density::Beard for Beard {
    fn at(&self, x: i32, y: i32, z: i32) -> f32 {
        if self.reach.contains(BlockPos::new(x, y, z)) { self.value(x, y, z) } else { 0.0 }
    }

    fn add(&self, out: &mut [f32], volume: &Volume) {
        let Bounds { min, max } = self.reach;
        let range = |axis: usize, min: i32, max: i32| {
            let (step, from) = (volume.step[axis], volume.min[axis]);
            let last = (max - from).div_euclid(step).min(volume.size[axis] - 1);
            (min - from).max(0).div_euclid(step)..=last
        };
        for z in range(2, min.z, max.z) {
            for x in range(0, min.x, max.x) {
                for y in range(1, min.y, max.y) {
                    let value = self.value(volume.at(0, x), volume.at(1, y), volume.at(2, z));
                    out[volume.index(x, y, z)] = value;
                }
            }
        }
    }
}
