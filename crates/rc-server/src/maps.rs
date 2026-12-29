//! Maps: what they show, who looks at them, and the search for what explorer maps lead to.
//!
//! A map costs 16 KiB. It therefore only lies in memory while someone looks at it, and unexplored
//! ones do not even need that. Clients receive only the rectangle that changed.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use parking_lot::Mutex;
use rc_data::GameData;
use rc_data::raw::Chart;
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::generator::Generator;
use rc_world::item::MapChange;
use rc_world::storage::Storage;
use rc_world::{Chunk, ChunkPos, Dim, ItemStack};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::Event;
use crate::packets::{self, sound};
use crate::player::GameMode;
use crate::pool::{Pool, Priority};
use crate::props::{COLORS, color_of};
use crate::server::Server;
use crate::world::{Pid, World};

/// Pixels per side
pub const SIZE: usize = 128;
const HOME: &str = "minecraft:overworld";
const MAX_SCALE: u8 = 4;
const MAX_BANNERS: usize = 256;
/// Ticks after which an unused map leaves memory
const REST: u64 = 1200;
/// Structures closer than this many chunks are no destination.
const GAP: i32 = 5;

/// Numbers of the markers that do not come from items
mod mark {
    pub const PLAYER: u8 = 0;
    pub const FRAME: u8 = 1;
    pub const OFF_MAP: u8 = 6;
    pub const OFF_LIMITS: u8 = 7;
    pub const BANNER: u8 = 10;
}

/// Brightness levels of a color
const LOW: u8 = 0;
const NORMAL: u8 = 1;
const HIGH: u8 = 2;
const LOWEST: u8 = 3;
/// Numbers of the colors the server itself knows
const LAVA: u8 = 4;
const WATER: u8 = 12;
const ORANGE: u8 = 15;
const BROWN: u8 = 26;

type Colors = [u8; SIZE * SIZE];

/// A marker as clients receive it: kind, position in half pixels, rotation in sixteenths
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Marker {
    pub kind: u8,
    pub at: [i8; 2],
    pub turn: u8,
}

/// First and last column and row
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Patch {
    from: [u8; 2],
    to: [u8; 2],
}

const WHOLE: Patch = Patch { from: [0; 2], to: [SIZE as u8 - 1; 2] };

struct Viewer {
    pid: Pid,
    /// What they have not received yet
    stale: Option<Patch>,
    markers: Vec<Marker>,
    /// They have received the markers at least once.
    greeted: bool,
    /// They carry the map and are shown on it.
    carries: bool,
    step: u8,
}

struct Framed {
    pos: BlockPos,
    /// Direction of the frame, 0 south to 3 east
    side: i8,
    entity: i32,
}

pub struct Map {
    pub center: [i32; 2],
    pub scale: u8,
    pub locked: bool,
    tracking: bool,
    /// Shows players outside even at a great distance
    unlimited: bool,
    /// Name of the dimension if it is not the Overworld
    foreign: Option<Box<str>>,
    /// Missing as long as everything is unexplored
    colors: Option<Box<Colors>>,
    banners: Vec<(BlockPos, u8)>,
    frames: Vec<Framed>,
    viewers: Vec<Viewer>,
    /// Goes up with every change
    version: u32,
    saved: u32,
    saving: bool,
    used: u64,
    last_save: u64,
}

impl Map {
    /// An empty map whose grid cell contains this position.
    pub fn new(x: i32, z: i32, scale: u8) -> Self {
        let size = 128 << scale;
        Self {
            center: [x, z].map(|v| (v + 64).div_euclid(size) * size + size / 2 - 64),
            scale,
            locked: false,
            tracking: true,
            unlimited: false,
            foreign: None,
            colors: None,
            banners: Vec::new(),
            frames: Vec::new(),
            viewers: Vec::new(),
            version: 1,
            saved: 0,
            saving: false,
            used: 0,
            last_save: 0,
        }
    }

    /// Does the map show this dimension?
    pub fn shows(&self, dim: Dim) -> bool {
        self.foreign.as_deref().unwrap_or(HOME) == dim.name()
    }

    fn set_dim(&mut self, dim: Dim) {
        self.foreign = Some(dim.name()).filter(|name| *name != HOME).map(Into::into);
    }

    /// The next larger map, still unexplored.
    fn enlarged(&self) -> Self {
        let mut map = Self::new(self.center[0], self.center[1], (self.scale + 1).min(MAX_SCALE));
        (map.tracking, map.unlimited, map.foreign) = (self.tracking, self.unlimited, self.foreign.clone());
        map
    }

    /// A copy that never changes again.
    fn frozen(&self) -> Self {
        let mut map = Self::new(0, 0, self.scale);
        (map.center, map.locked, map.tracking, map.unlimited) = (self.center, true, self.tracking, self.unlimited);
        (map.foreign, map.colors, map.banners) = (self.foreign.clone(), self.colors.clone(), self.banners.clone());
        map
    }

    pub fn color(&self, x: usize, z: usize) -> u8 {
        self.colors.as_ref().map_or(0, |colors| colors[z * SIZE + x])
    }

    fn paint(&mut self, x: usize, z: usize, color: u8) -> bool {
        if self.color(x, z) == color {
            return false;
        }
        self.colors.get_or_insert_with(|| Box::new([0; SIZE * SIZE]))[z * SIZE + x] = color;
        let at = [x as u8, z as u8];
        for viewer in &mut self.viewers {
            let patch = viewer.stale.get_or_insert(Patch { from: at, to: at });
            for i in 0..2 {
                patch.from[i] = patch.from[i].min(at[i]);
                patch.to[i] = patch.to[i].max(at[i]);
            }
        }
        true
    }

    fn viewer(&mut self, pid: Pid) -> &mut Viewer {
        let index = self.viewers.iter().position(|viewer| viewer.pid == pid).unwrap_or_else(|| {
            // Whoever receives a map for the first time knows it as empty.
            let stale = self.colors.is_some().then_some(WHOLE);
            let viewer = Viewer { pid, stale, markers: Vec::new(), greeted: false, carries: false, step: 0 };
            self.viewers.push(viewer);
            self.viewers.len() - 1
        });
        &mut self.viewers[index]
    }

    /// Marker for a position. `None` if it lies outside.
    fn marker(&self, kind: u8, pos: [f64; 2], degrees: f32) -> Option<Marker> {
        let at = self.offset(pos);
        if at.iter().any(|v| v.abs() > 63.0) {
            return None;
        }
        Some(Marker { kind, at: at.map(half_pixels), turn: sixteenths(degrees) })
    }

    /// Players remain visible at the edge, with a different symbol.
    fn person(&self, pos: [f64; 2], yaw: f32) -> Option<Marker> {
        let at = self.offset(pos);
        if at.iter().all(|v| v.abs() <= 63.0) {
            return self.marker(mark::PLAYER, pos, yaw);
        }
        let kind = match at.iter().all(|v| v.abs() < 320.0) {
            true => mark::OFF_MAP,
            false if self.unlimited => mark::OFF_LIMITS,
            false => return None,
        };
        Some(Marker { kind, at: at.map(half_pixels), turn: 0 })
    }

    /// Distance to the center in pixels
    fn offset(&self, pos: [f64; 2]) -> [f64; 2] {
        std::array::from_fn(|i| (pos[i] - f64::from(self.center[i])) / f64::from(1 << self.scale))
    }

    pub fn store(&self) -> Compound {
        let place = |p: BlockPos| Nbt::IntArray(vec![p.x, p.y, p.z]);
        let banner = |(pos, color): &(BlockPos, u8)| {
            Compound::new().with("pos", place(*pos)).with("color", COLORS[usize::from(*color & 15)]).into()
        };
        let frame = |frame: &Framed| {
            let turn = i32::from(frame.side) * 90;
            Compound::new().with("pos", place(frame.pos)).with("rotation", turn).with("entity_id", frame.entity).into()
        };
        let colors = self.colors.as_ref().map_or_else(|| vec![0; SIZE * SIZE], |colors| colors.to_vec());
        Compound::new()
            .with("dimension", self.foreign.as_deref().unwrap_or(HOME))
            .with("xCenter", self.center[0])
            .with("zCenter", self.center[1])
            .with("scale", self.scale as i8)
            .with("colors", colors)
            .with("trackingPosition", self.tracking)
            .with("unlimitedTracking", self.unlimited)
            .with("locked", self.locked)
            .with("banners", self.banners.iter().map(banner).collect::<Vec<Nbt>>())
            .with("frames", self.frames.iter().map(frame).collect::<Vec<Nbt>>())
    }

    pub fn restore(tag: &Compound) -> Self {
        let int = |key: &str| tag.int(key).unwrap_or(0) as i32;
        let place = |tag: &Compound| match tag.get("pos") {
            Some(Nbt::IntArray(p)) => <[i32; 3]>::try_from(&p[..]).ok().map(|[x, y, z]| BlockPos::new(x, y, z)),
            _ => None,
        };
        let list = |key: &str| tag.list(key).unwrap_or_default().iter().filter_map(Nbt::as_compound);
        let mut map = Self::new(0, 0, int("scale").clamp(0, i32::from(MAX_SCALE)) as u8);
        map.center = [int("xCenter"), int("zCenter")];
        map.locked = int("locked") != 0;
        map.tracking = tag.int("trackingPosition").unwrap_or(1) != 0;
        map.unlimited = int("unlimitedTracking") != 0;
        map.foreign = tag.string("dimension").filter(|name| *name != HOME).map(Into::into);
        if let Some(Nbt::ByteArray(colors)) = tag.get("colors")
            && colors.iter().any(|color| *color != 0)
        {
            map.colors = colors.clone().into_boxed_slice().try_into().ok();
        }
        let banner = |tag: &Compound| Some((place(tag)?, color_of(tag.string("color")?)? as u8));
        map.banners = list("banners").filter_map(banner).take(MAX_BANNERS).collect();
        let frame = |tag: &Compound| {
            let side = (tag.int("rotation")? / 90) as i8;
            Some(Framed { pos: place(tag)?, side, entity: tag.int("entity_id").unwrap_or(0) as i32 })
        };
        map.frames = list("frames").filter_map(frame).collect();
        map.saved = map.version;
        map
    }
}

fn half_pixels(offset: f64) -> i8 {
    match offset {
        v if v <= -63.0 => -128,
        v if v >= 63.0 => 127,
        v => (v * 2.0 + 0.5) as i8,
    }
}

fn sixteenths(degrees: f32) -> u8 {
    let degrees = degrees % 360.0;
    ((degrees + if degrees < 0.0 { -8.0 } else { 8.0 }) * 16.0 / 360.0) as i32 as u8 & 15
}

/// Draws what the surroundings of a player look like, a sixteenth of the columns per step.
fn survey(data: &GameData, world: &World, map: &mut Map, pos: [f64; 3], step: u8) {
    let size = 1i32 << map.scale;
    let radius = SIZE as i32 / size;
    let [cx, cz] = [0, 1].map(|i| ((pos[i * 2] - f64::from(map.center[i])) / f64::from(size)).floor() as i32 + 64);
    let mut changed = false;
    for px in (cx - radius + 1).max(0)..(cx + radius).min(SIZE as i32) {
        if px & 15 != i32::from(step & 15) && !changed {
            continue;
        }
        changed = false;
        let mut before = 0.0;
        let mut near: Option<(ChunkPos, Option<&Chunk>)> = None;
        for pz in (cz - radius - 1).max(-1)..(cz + radius).min(SIZE as i32) {
            let far = (px - cx).pow(2) + (pz - cz).pow(2);
            let [x, z] = [(px, 0), (pz, 1)].map(|(p, i)| (map.center[i] / size + p - 64) * size);
            let at = ChunkPos::new(x >> 4, z >> 4);
            if near.is_none_or(|(pos, _)| pos != at) {
                near = Some((at, world.live(at).map(|live| &*live.chunk)));
            }
            let Some((_, Some(chunk))) = near else { continue };
            let (height, depth, color) =
                if chunk.dim.has_ceiling() { noise(x, z) } else { summit(data, chunk, x, z, size) };
            let grain = f64::from((px + pz) & 1);
            let light = if color == WATER {
                match depth * 0.1 + grain * 0.2 {
                    d if d < 0.5 => HIGH,
                    d if d > 0.9 => LOW,
                    _ => NORMAL,
                }
            } else {
                match (height - before) * 4.0 / f64::from(size + 4) + (grain - 0.5) * 0.4 {
                    d if d > 0.6 => HIGH,
                    d if d < -0.6 => LOW,
                    _ => NORMAL,
                }
            };
            before = height;
            // The edge of the circle frays.
            let frayed = far > (radius - 2).pow(2) && (px + pz) & 1 == 0;
            if pz >= 0 && far < radius * radius && !frayed {
                // Without a color, the brightness does not count either.
                let shade = if color == 0 { 0 } else { color * 4 + light };
                changed |= map.paint(px as usize, pz as usize, shade);
            }
        }
        map.version += u32::from(changed);
    }
}

/// Under a roof there is nothing to see, only a pattern of dirt and stone.
fn noise(x: i32, z: i32) -> (f64, f64, u8) {
    const DIRT: u8 = 10;
    const STONE: u8 = 11;
    let v = x.wrapping_add(z.wrapping_mul(231_871));
    let v = v.wrapping_mul(v).wrapping_mul(31_287_121).wrapping_add(v.wrapping_mul(11));
    (100.0, 0.0, if v >> 20 & 1 == 0 { DIRT } else { STONE })
}

/// Mean height, mean water depth and most frequent color of a square of columns in a chunk.
fn summit(data: &GameData, chunk: &Chunk, x: i32, z: i32, size: i32) -> (f64, f64, u8) {
    let mut votes = [0u16; 64];
    let (mut heights, mut depths) = (0i64, 0i64);
    let (mut best, mut most) = (0, 0);
    for (x, z) in (0..size * size).map(|i| (x + i / size, z + i % size)) {
        let (y, depth, color) = top(data, chunk, x, z);
        heights += i64::from(y);
        depths += i64::from(depth);
        let votes = &mut votes[usize::from(color & 63)];
        *votes += 1;
        if *votes > most {
            (best, most) = (color, *votes);
        }
    }
    let count = f64::from(size * size);
    (heights as f64 / count, depths as f64 / count, best)
}

/// Height, water depth and color of the topmost visible block.
fn top(data: &GameData, chunk: &Chunk, x: i32, z: i32) -> (i32, i32, u8) {
    use rc_world::chunk::MIN_Y;
    let column = ((z & 15) << 4 | x & 15) as usize;
    let mut y = MIN_Y + i32::from(chunk.heights.surface[column]) - 1;
    while y >= MIN_Y {
        let state = chunk.get(x, y, z);
        let color = data.map_color[usize::from(state)];
        if color == 0 {
            y -= 1;
            continue;
        }
        let fluid = |state: u16| data.fluid[usize::from(state)];
        if fluid(state) == 0 {
            return (y, 0, color);
        }
        let mut floor = y - 1;
        while floor > MIN_Y && fluid(chunk.get(x, floor, z)) != 0 {
            floor -= 1;
        }
        let own = match fluid(state) {
            _ if data.is_sturdy(state, 1) => color,
            1 => WATER,
            _ => LAVA,
        };
        return (y, y - floor, own);
    }
    (MIN_Y, 0, 0)
}

/// Sketches land and water on an explorer map.
fn sketch(data: &GameData, generator: &Generator, map: &mut Map) {
    let wet = data.tag("minecraft:worldgen/biome", "minecraft:water_on_map_outlines");
    let size = 1 << map.scale;
    let place = |v: usize, i: usize| (map.center[i] / size + v as i32 - 64) * size;
    let water: Vec<bool> = (0..SIZE * SIZE)
        .map(|i| wet.contains(&i32::from(generator.biome(place(i % SIZE, 0), place(i / SIZE, 1)))))
        .collect();
    for z in 1..SIZE - 1 {
        for x in 1..SIZE - 1 {
            let around = (0..9).filter(|i| *i != 4 && water[(z + i / 3 - 1) * SIZE + x + i % 3 - 1]).count();
            let shade = if water[z * SIZE + x] {
                let light = match around {
                    8 if z % 2 == 0 => {
                        let wave = (x as i32 + ((z as f32).sin() * 7.0) as i32) / 8 % 5;
                        [LOW, NORMAL, HIGH, NORMAL, LOW][wave.unsigned_abs() as usize]
                    }
                    8 => continue,
                    6.. => NORMAL,
                    2.. => LOW,
                    _ => LOWEST,
                };
                ORANGE * 4 + light
            } else if around > 0 {
                BROWN * 4 + if around > 3 { NORMAL } else { LOWEST }
            } else {
                continue;
            };
            map.paint(x, z, shade);
        }
    }
}

enum Entry {
    /// On its way from the disk
    Loading,
    /// The file is missing or unreadable.
    Lost,
    Here(Box<Map>),
}

/// A search for a structure and what happens with the result
struct Quest {
    goals: Vec<String>,
    from: BlockPos,
    gap: i32,
    /// Also draw a map of the destination in this size
    zoom: Option<u8>,
    dim: Dim,
    then: Box<dyn FnOnce(&mut Server, Option<Found>) + Send>,
}

pub struct Found {
    pub pos: BlockPos,
    pub map: Option<Box<Map>>,
}

/// Writes maps in the background, never two at once.
struct Archive {
    data: &'static GameData,
    storage: Arc<Storage>,
    /// Number of the next map
    next: AtomicI32,
    guard: Mutex<()>,
}

impl Archive {
    fn write(&self, id: i32, content: Compound) -> bool {
        let _guard = self.guard.lock();
        let count = Compound::new().with("map", self.next.load(Ordering::Relaxed) - 1);
        let done = self.storage.save_map(self.data, "last_id", count);
        let done = done.and_then(|()| self.storage.save_map(self.data, &id.to_string(), content));
        if let Err(e) = &done {
            crate::error!("Map {id} not saved: {e}");
        }
        done.is_ok()
    }
}

pub struct Maps {
    archive: Arc<Archive>,
    known: FxHashMap<i32, Entry>,
    quests: VecDeque<Quest>,
    searching: bool,
    /// Ends the running search
    halt: Arc<AtomicBool>,
    /// Entities for which a search is already on its way
    asked: FxHashSet<i32>,
}

impl Maps {
    pub fn new(data: &'static GameData, storage: Arc<Storage>) -> Self {
        let last = storage.load_map("last_id").unwrap_or_else(|e| {
            warning!("Counter of the maps not readable: {e}");
            None
        });
        let next = last.and_then(|tag| tag.int("map")).map_or(0, |id| id as i32 + 1);
        Self {
            archive: Arc::new(Archive { data, storage, next: next.into(), guard: Mutex::default() }),
            known: FxHashMap::default(),
            quests: VecDeque::new(),
            searching: false,
            halt: Arc::default(),
            asked: FxHashSet::default(),
        }
    }

    pub fn get(&self, id: i32) -> Option<&Map> {
        match self.known.get(&id)? {
            Entry::Here(map) => Some(map),
            _ => None,
        }
    }

    fn get_mut(&mut self, id: i32) -> Option<&mut Map> {
        match self.known.get_mut(&id)? {
            Entry::Here(map) => Some(map),
            _ => None,
        }
    }

    /// Takes in a new map and returns its number.
    pub fn add(&mut self, mut map: Map, tick: u64) -> i32 {
        let id = self.archive.next.fetch_add(1, Ordering::Relaxed);
        map.used = tick;
        self.known.insert(id, Entry::Here(Box::new(map)));
        id
    }

    fn read(archive: &Archive, id: i32) -> Entry {
        match archive.storage.load_map(&id.to_string()) {
            Ok(Some(tag)) => Entry::Here(Box::new(Map::restore(&tag))),
            Ok(None) => Entry::Lost,
            Err(e) => {
                warning!("Map {id} not readable: {e}");
                Entry::Lost
            }
        }
    }

    /// Size and lock of a map right away, even if it still has to be read.
    pub fn sheet(&mut self, id: i32, tick: u64) -> Option<(u8, bool)> {
        if !matches!(self.known.get(&id), Some(Entry::Here(_) | Entry::Lost)) {
            self.known.insert(id, Self::read(&self.archive, id));
        }
        let map = self.get_mut(id)?;
        map.used = tick;
        Some((map.scale, map.locked))
    }

    /// Saves changed maps and lets go of unused ones. Once per second.
    fn maintain(&mut self, pool: &Pool, events: &crossbeam_channel::Sender<Event>, tick: u64, autosave: u64) {
        self.known.retain(|_, entry| match entry {
            Entry::Here(map) => map.version != map.saved || map.saving || tick < map.used + REST,
            Entry::Loading => true,
            // Perhaps someone puts the file back.
            Entry::Lost => !tick.is_multiple_of(REST),
        });
        for (id, entry) in &mut self.known {
            let Entry::Here(map) = entry else { continue };
            let due = map.saved == 0 || tick >= map.last_save + autosave || tick >= map.used + REST;
            if map.version == map.saved || map.saving || !due {
                continue;
            }
            (map.saving, map.last_save) = (true, tick);
            let (id, version, content) = (*id, map.version, map.store());
            let (archive, events) = (self.archive.clone(), events.clone());
            pool.spawn(Priority::Low, move || {
                let done = archive.write(id, content);
                let _ = events.send(Event::Task(Box::new(move |server| {
                    if let Some(map) = server.maps.get_mut(id) {
                        map.saving = false;
                        if done {
                            map.saved = version;
                        }
                    }
                })));
            });
        }
    }

    /// Ends the search so that the threads can stop.
    pub fn halt(&mut self) {
        self.halt.store(true, Ordering::Relaxed);
        self.quests.clear();
    }

    /// Writes everything that changed. Only when stopping, after the threads have finished.
    pub fn save_all(&mut self) {
        for (id, entry) in &mut self.known {
            if let Entry::Here(map) = entry
                && map.version != map.saved
                && self.archive.write(*id, map.store())
            {
                map.saved = map.version;
            }
        }
    }

    /// Loaded maps and the memory their images take
    pub fn stats(&self) -> (usize, usize) {
        let maps = || self.known.keys().filter_map(|id| self.get(*id));
        (maps().count(), maps().filter(|map| map.colors.is_some()).count() * size_of::<Colors>())
    }
}

impl Server {
    /// A map for looking at. If it is not in memory yet, it is fetched and appears a little later.
    fn open_map(&mut self, id: i32) -> Option<&mut Map> {
        let tick = self.world.tick;
        if !self.maps.known.contains_key(&id) {
            self.maps.known.insert(id, Entry::Loading);
            let (archive, events) = (self.maps.archive.clone(), self.net.events.clone());
            self.world.pool.spawn(Priority::High, move || {
                let entry = Maps::read(&archive, id);
                let _ = events.send(Event::Task(Box::new(move |server| {
                    if let Some(place @ Entry::Loading) = server.maps.known.get_mut(&id) {
                        *place = entry;
                    }
                })));
            });
        }
        let map = self.maps.get_mut(id)?;
        map.used = tick;
        Some(map)
    }

    pub fn tend_maps(&mut self) {
        let autosave = self.config.settings.performance.autosave_seconds.max(10) * 20;
        self.maps.maintain(&self.world.pool, &self.net.events, self.world.tick, autosave);
    }

    /// Maps in the hands of a player and on the cartography table in front of them.
    pub fn consult_maps(&mut self, pid: Pid) {
        for offhand in [false, true] {
            let Some(player) = self.players.get(pid) else { return };
            let item = player.hand(offhand);
            if item.is_empty() || item.components.is_none() && self.data.chart(item.id).is_none() {
                continue;
            }
            let item = item.clone();
            match item.map() {
                Some(id) => self.consult(pid, id, &item, true),
                None if self.data.chart(item.id).is_some() => self.reveal(pid, &item),
                None => {}
            }
        }
        let table = self.players.get(pid).and_then(|player| player.window.as_ref());
        let table = table.filter(|window| window.kind == crate::inventory::Kind::Cartography);
        if let Some(item) = table.and_then(|window| window.grid.first()).filter(|item| item.map().is_some()).cloned()
            && let Some(id) = item.map()
        {
            self.consult(pid, id, &item, false);
        }
    }

    fn consult(&mut self, pid: Pid, id: i32, item: &ItemStack, held: bool) {
        if self.open_map(id).is_none() {
            return;
        }
        let pos = self.players[pid].pos;
        let Some(map) = self.maps.get_mut(id) else { return };
        let viewer = map.viewer(pid);
        viewer.carries |= held;
        viewer.step = viewer.step.wrapping_add(1);
        let step = viewer.step;
        if held && !map.locked && map.shows(self.world.dim) {
            survey(self.data, &self.world, map, pos, step);
            if step.is_multiple_of(20) {
                let count = map.banners.len();
                map.banners.retain(|(at, color)| {
                    let state = self.world.get(*at);
                    state.is_none_or(|state| banner_color(self.data, state) == Some(*color))
                });
                map.version += u32::from(map.banners.len() != count);
            }
        }
        self.present(pid, id, item, step.is_multiple_of(5));
    }

    /// Sends a viewer what is new on a map. The markers only when they are `due`.
    fn present(&mut self, pid: Pid, id: i32, item: &ItemStack, due: bool) {
        let Some(map) = self.maps.get(id) else { return };
        let Some(own) = map.viewers.iter().position(|viewer| viewer.pid == pid) else { return };
        let due = due || !map.viewers[own].greeted;
        if !due && map.viewers[own].stale.is_none() {
            return;
        }
        let markers = due.then(|| {
            let carries = |viewer: &&Viewer| {
                viewer.carries
                    && self.players.get(viewer.pid).is_some_and(|p| p.items.iter().any(|item| item.map() == Some(id)))
            };
            let people = map.viewers.iter().filter(carries).filter(|_| map.tracking);
            let people = people.filter_map(|viewer| {
                let player = self.players.get(viewer.pid).filter(|player| map.shows(player.dim))?;
                map.person([player.pos[0], player.pos[2]], player.yaw)
            });
            let middle = |p: BlockPos| [p.x, p.z].map(f64::from);
            let banners = map.banners.iter();
            let banners =
                banners.filter_map(|(at, color)| map.marker(mark::BANNER + color, middle(*at).map(|v| v + 0.5), 180.0));
            let frames = map.frames.iter();
            let frames = frames.filter_map(|f| map.marker(mark::FRAME, middle(f.pos), f32::from(f.side) * 90.0));
            let goals = item.map_goals().into_iter();
            let goals = goals.filter_map(|(kind, at, turn)| map.marker(kind as u8, at, turn));
            goals.chain(banners).chain(frames).chain(people).collect::<Vec<Marker>>()
        });
        let Some(map) = self.maps.get_mut(id) else { return };
        let viewer = &mut map.viewers[own];
        let markers = markers.filter(|markers| !viewer.greeted || *markers != viewer.markers);
        let stale = viewer.stale.take();
        if markers.is_none() && stale.is_none() {
            return;
        }
        viewer.greeted = true;
        if let Some(markers) = &markers {
            viewer.markers.clone_from(markers);
        }
        let patch = stale.map(|patch| {
            let [width, height] = [0, 1].map(|i| patch.to[i] - patch.from[i] + 1);
            let (from, colors) = (patch.from, map.colors.as_deref());
            let rows = (0..height).flat_map(move |z| {
                let start = usize::from(from[1] + z) * SIZE + usize::from(from[0]);
                colors.map_or(&[][..], |colors| &colors[start..start + usize::from(width)])
            });
            (from, [width, height], rows.copied())
        });
        let packet = packets::map_item_data(id, map.scale, map.locked, markers.as_deref(), patch);
        if let Some(player) = self.players.get_mut(pid) {
            player.out.send(packet);
        }
    }

    /// A map hangs in a frame. Everyone nearby sees it.
    pub fn exhibit(&mut self, cell: ChunkPos, item: &ItemStack, pos: BlockPos, face: usize, entity: i32) {
        let Some(id) = item.map().filter(|_| !self.tracker.watchers(cell).is_empty()) else { return };
        let Some(map) = self.open_map(id) else { return };
        let side = [-1, -1, 2, 0, 1, 3][face];
        match map.frames.iter_mut().find(|frame| frame.pos == pos) {
            Some(frame) => frame.entity = entity,
            None => {
                map.frames.push(Framed { pos, side, entity });
                map.version += 1;
            }
        }
        for index in 0..self.tracker.watchers(cell).len() {
            let pid = self.tracker.watchers(cell)[index];
            if let Some(map) = self.maps.get_mut(id) {
                map.viewer(pid);
                self.present(pid, id, item, true);
            }
        }
    }

    /// A map was taken out of a frame.
    pub fn unhang(&mut self, item: &ItemStack, pos: BlockPos) {
        let Some(id) = item.map() else { return };
        if self.maps.sheet(id, self.world.tick).is_some()
            && let Some(map) = self.maps.get_mut(id)
        {
            map.frames.retain(|frame| frame.pos != pos);
            map.version += 1;
        }
    }

    pub fn forget_viewer(&mut self, pid: Pid) {
        for entry in self.maps.known.values_mut() {
            if let Entry::Here(map) = entry {
                map.viewers.retain(|viewer| viewer.pid != pid);
            }
        }
    }

    /// Begins drawing on an empty map.
    pub fn unfold_map(&mut self, pid: Pid, offhand: bool) {
        let Some(filled) = self.data.item_id("filled_map") else { return };
        let at = self.players[pid].block();
        let mut map = Map::new(at.x, at.z, 0);
        map.set_dim(self.world.dim);
        let id = self.maps.add(map, self.world.tick);
        let mut item = ItemStack::new(filled, 1);
        item.set_map(id);
        let creative = self.players[pid].mode == GameMode::Creative;
        if !creative {
            self.exchange(pid, offhand, item);
        } else if !self.players[pid].collect(&mut item) {
            self.throw(pid, item);
        }
        self.sound("ui.cartography_table.take_result", sound::PLAYERS, self.players[pid].pos, 1.0, 1.0);
    }

    /// Notes a banner on the map or crosses it out again. `false` if there is none.
    pub fn note_banner(&mut self, item: &ItemStack, pos: BlockPos) -> bool {
        let Some(color) = banner_color(self.data, self.world.block(pos)) else { return false };
        let Some(id) = item.map() else { return false };
        if self.maps.sheet(id, self.world.tick).is_none() {
            return false;
        }
        let Some(map) = self.maps.get_mut(id).filter(|map| !map.locked && map.shows(self.world.dim)) else {
            return false;
        };
        if map.marker(0, [pos.x, pos.z].map(|v| f64::from(v) + 0.5), 0.0).is_none() {
            return false;
        }
        match map.banners.iter().position(|(at, _)| *at == pos) {
            Some(index) => _ = map.banners.remove(index),
            None if map.banners.len() < MAX_BANNERS => map.banners.push((pos, color)),
            None => return false,
        }
        map.version += 1;
        true
    }

    /// Enlarged and locked maps are new ones as soon as they leave the workplace.
    pub fn finish_map(&mut self, item: &mut ItemStack) {
        let Some(change) = item.map_change() else { return };
        item.set_map_change(None);
        let Some(id) = item.map() else { return };
        let tick = self.world.tick;
        if self.maps.sheet(id, tick).is_none() {
            return;
        }
        let Some(map) = self.maps.get(id) else { return };
        let map = match change {
            MapChange::Lock => map.frozen(),
            MapChange::Scale => map.enlarged(),
        };
        item.set_map(self.maps.add(map, tick));
    }

    // ---- Explorer maps ---------------------------------------------------------------

    /// Looks for a structure in the background and then continues. One search after the other, so
    /// that the threads stay free for the terrain.
    pub fn seek(
        &mut self,
        (goals, from, gap): (Vec<String>, BlockPos, i32),
        zoom: Option<u8>,
        then: impl FnOnce(&mut Self, Option<Found>) + Send + 'static,
    ) {
        self.maps.quests.push_back(Quest { goals, from, gap, zoom, dim: self.world.dim, then: Box::new(then) });
        self.next_quest();
    }

    fn next_quest(&mut self) {
        if self.maps.searching {
            return;
        }
        let Some(Quest { goals, from, gap, zoom, dim, then }) = self.maps.quests.pop_front() else { return };
        self.maps.searching = true;
        let (data, halt, events) = (self.data, self.maps.halt.clone(), self.net.events.clone());
        let generator = self.visit(dim, |server| server.world.generator().clone());
        self.world.pool.spawn(Priority::Low, move || {
            let search = || {
                let pos = generator.seek(&goals, from, gap, &halt)?;
                let map = zoom.map(|zoom| {
                    let mut map = Box::new(Map::new(pos.x, pos.z, zoom.min(MAX_SCALE)));
                    map.unlimited = true;
                    map.set_dim(dim);
                    sketch(data, &generator, &mut map);
                    map
                });
                Some(Found { pos, map })
            };
            // Even after a crash, the next one has to get its turn.
            let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(search)).unwrap_or_default();
            let _ = events.send(Event::Task(Box::new(move |server| {
                server.maps.searching = false;
                server.visit(dim, |server| then(server, found));
                server.next_quest();
            })));
        });
    }

    /// Finds the destination of an explorer map. The result is the finished item.
    fn chart(
        &mut self,
        chart: &'static Chart,
        from: BlockPos,
        then: impl FnOnce(&mut Self, Option<ItemStack>) + Send + 'static,
    ) {
        self.seek((chart.goals.clone(), from, GAP), Some(chart.zoom), move |server, found| {
            let item = found.and_then(|found| {
                let mut item = ItemStack::new(chart.item, 1);
                item.set_map(server.maps.add(*found.map?, server.world.tick));
                item.set_map_goal(chart.mark, [found.pos.x, found.pos.z].map(f64::from));
                Some(item)
            });
            then(server, item);
        });
    }

    /// A map from a chest shows its destination as soon as someone holds it in their hand.
    fn reveal(&mut self, pid: Pid, item: &ItemStack) {
        let Some(chart) = self.data.chart(item.id) else { return };
        let (entity, from) = (self.players[pid].entity, self.players[pid].block());
        if !self.maps.asked.insert(entity) {
            return;
        }
        self.chart(chart, from, move |server, found| {
            server.maps.asked.remove(&entity);
            let item = found.unwrap_or_else(|| {
                // Nothing far and wide: at least it shows the surroundings.
                let mut item = ItemStack::new(chart.item, 1);
                item.set_map(server.maps.add(Map::new(from.x, from.z, chart.zoom), server.world.tick));
                item
            });
            let Some(player) = server.players.get_mut(pid) else { return };
            let blank = |held: &&mut ItemStack| held.id == chart.item && held.map().is_none();
            let Some(place) = player.items.iter_mut().find(blank) else { return };
            let mut rest = std::mem::replace(place, item);
            rest.count -= 1;
            if rest.count > 0 && !player.collect(&mut rest) {
                server.throw(pid, rest);
            }
        });
    }

    /// Looks up where the next unfinished explorer map of a villager leads.
    pub fn draft_wares(&mut self, entity: i32, pos: BlockPos, offers: &[crate::folk::Offer]) {
        let Some(offer) = offers.iter().find(|offer| offer.vague()) else { return };
        let Some(chart) = self.data.chart(offer.gives.id) else { return };
        if self.maps.asked.insert(entity) {
            self.chart(chart, pos, move |server, found| {
                server.maps.asked.remove(&entity);
                server.stock_map(entity, chart.item, found);
            });
        }
    }
}

fn banner_color(data: &GameData, state: u16) -> Option<u8> {
    let name = data.block(state).short_name();
    let color = name.strip_suffix("_wall_banner").or_else(|| name.strip_suffix("_banner"))?;
    color_of(color).map(|color| color as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centers_follow_the_grid_of_the_game() {
        assert_eq!(Map::new(0, 0, 0).center, [0, 0]);
        assert_eq!(Map::new(64, -65, 0).center, [128, -128]);
        assert_eq!(Map::new(0, 0, 1).center, [64, 64]);
        assert_eq!(Map::new(-100, 500, 2).center, [-320, 704]);
        assert_eq!(Map::new(0, 0, 4).center, [960, 960]);
    }

    #[test]
    fn unexplored_maps_need_no_image_and_survive_saving() {
        let mut map = Map::new(0, 0, 0);
        assert!(map.colors.is_none() && !map.paint(3, 4, 0) && map.colors.is_none());
        assert!(map.paint(3, 4, 50) && !map.paint(3, 4, 50));
        map.banners.push((BlockPos::new(1, 64, -2), 14));
        map.frames.push(Framed { pos: BlockPos::new(5, 70, 5), side: 2, entity: 9 });
        let back = Map::restore(&map.store());
        assert_eq!((back.color(3, 4), back.color(4, 3), back.center, back.scale), (50, 0, [0, 0], 0));
        assert_eq!((back.banners, back.frames[0].side), (vec![(BlockPos::new(1, 64, -2), 14)], 2));
        assert!(Map::restore(&Map::new(0, 0, 3).store()).colors.is_none());
    }

    #[test]
    fn markers_stay_on_the_edge() {
        let mut map = Map::new(0, 0, 0);
        assert_eq!(map.person([10.0, -10.0], 90.0), Some(Marker { kind: mark::PLAYER, at: [20, -19], turn: 4 }));
        assert_eq!(map.person([200.0, 0.0], 0.0).map(|m| (m.kind, m.at[0])), Some((mark::OFF_MAP, 127)));
        assert_eq!(map.person([400.0, 0.0], 0.0), None);
        map.unlimited = true;
        assert_eq!(map.person([-400.0, 0.0], 0.0).map(|m| (m.kind, m.at[0])), Some((mark::OFF_LIMITS, -128)));
        assert_eq!(map.marker(mark::FRAME, [64.0, 0.0], 0.0), None);
    }
}
