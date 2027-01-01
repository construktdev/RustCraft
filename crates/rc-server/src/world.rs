//! The running world: which chunks are loaded, what changes and what of it belongs on the disk and
//! the wire.
//!
//! Path of a chunk: load or generate, light (needs the 3x3 neighborhood), encode. All of this runs
//! on background threads with immutable snapshots, the game loop only hands out jobs and inserts
//! results.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::sync::Arc;

use bytes::Bytes;
use crossbeam_channel::Sender;
use rc_data::{BlockSet, GameData, state_flags};
use rc_protocol::frame::FrameEncoder;
use rc_protocol::{BlockPos, Compound, Nbt, Write};
use rc_world::chunk::{self, AntiXray, BlockEntity, Chunk, ChunkPos, LOOSE, Light, Lodger, MIN_Y};
use rc_world::generator::Generator;
use rc_world::light::{self, Region};
use rc_world::storage::{Loaded, Storage};
use rc_world::{Dim, ItemStack};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::Event;
use crate::fire::Embers;
use crate::pistons::Moving;
use crate::pool::{Pool, Priority};
use crate::redstone::{self, Part};
use crate::vibrations::{Heard, Vibration};
use crate::voyage::Rift;

/// ID of a player while the server is running.
pub type Pid = usize;

/// From this many changes on, a fresh encoding is worthwhile.
const MAX_STALE: usize = 256;

pub enum Done {
    Loaded { pos: ChunkPos, chunk: Box<Chunk>, stored: bool },
    Failed { pos: ChunkPos },
    Lit { pos: ChunkPos, light: Box<Light>, stamp: u64 },
    Encoded { pos: ChunkPos, bytes: Bytes },
    Saved { pos: ChunkPos, version: u64, result: Result<(), String> },
}

enum Stage {
    Absent,
    Loading,
    /// Blocks present, light still missing
    Raw(Arc<Chunk>),
    Lighting(Arc<Chunk>),
    Full(Box<Live>),
}

struct Slot {
    stage: Stage,
    /// Number of view areas the chunk lies in
    refs: u32,
    /// Number of players close enough for something to happen here
    active: i32,
    wanted: bool,
    /// The whole neighborhood is loaded or in progress.
    started: bool,
    idle_since: u64,
}

impl Slot {
    fn new(tick: u64) -> Self {
        Self { stage: Stage::Absent, refs: 0, active: 0, wanted: false, started: false, idle_since: tick }
    }
}

struct Encoded {
    bytes: Bytes,
    /// Cells changed since the encoding
    stale: Vec<u32>,
    used: u64,
}

pub struct Live {
    pub chunk: Arc<Chunk>,
    /// Increases with every change.
    version: u64,
    saved: u64,
    saving: bool,
    last_save: u64,
    /// The last saved state contained pending ticks.
    saved_ticks: bool,
    encoding: Option<Vec<u32>>,
    encoded: Option<Encoded>,
    /// Players who have received this chunk
    pub viewers: Vec<Pid>,
    /// Cells changed in this tick
    changes: Vec<u32>,
    /// Changed block entities that clients see (signs)
    entity_changes: Vec<u32>,
}

/// Consequences of block changes that the game loop takes care of.
#[derive(Debug)]
pub enum Effect {
    Drop(BlockPos, ItemStack),
    /// Mining effect: particles and sound of the block
    Broken(BlockPos, u16),
    Fall(BlockPos, u16),
    Sound(BlockPos, &'static str, f32, f32),
    /// Animation the clients play themselves: a piston moves, a note sounds
    Event(BlockPos, u8, u8, u16),
    /// Particles and sounds the clients know by number
    Level(i32, BlockPos, i32),
    /// Redstone opened or closed a door, a trapdoor or a gate. The state tells which.
    Swing(BlockPos, u16),
    /// A redstone component acts beyond its own block.
    Act(BlockPos, Act),
    /// Bees leave the hive in this state all at once.
    Swarm(BlockPos, u16, Vec<Lodger>),
    /// A vibration flies to a sensor and takes this many ticks.
    Ripple([f64; 3], BlockPos, i32),
}

/// What redstone sets off outside the blocks
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Look again at who presses a plate, a button, a tripwire or a detector rail
    Press,
    Dispense,
    Craft,
    Prime,
    Ring,
    Note,
    /// Turn of a command block
    Order,
    /// Something may step out of a portal
    Haunt,
}

/// A pending reaction to a block change
#[derive(Clone, Copy, Debug)]
pub enum Update {
    /// The block itself is new here and adapts to its surroundings.
    Shape(BlockPos),
    /// Something next to it changed.
    Near(BlockPos),
    /// Only the redstone signal around it may have changed.
    Poke(BlockPos),
    /// This cell went from one state to another.
    Changed(BlockPos, u16, u16),
    /// Comparators may read something else here.
    Measure(BlockPos),
}

/// Something a piston or note block does after all block ticks: position, action, detail, block
pub type BlockEvent = (BlockPos, u8, u8, u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TickKind {
    Fluid,
    Block,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct WorldStats {
    pub full: usize,
    pub pending: usize,
    pub memory: usize,
    pub cached: usize,
}

/// A pending block tick. They run in the order of the fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Scheduled {
    due: u64,
    /// The lower, the sooner among those due at the same time
    urgency: i8,
    sequence: u64,
    kind: TickKind,
    cell: [i32; 3],
    /// Block it was scheduled for, 0 for fluids
    block: u16,
}

impl Scheduled {
    fn key(&self) -> TickKey {
        (self.kind, self.cell, self.block)
    }
}

type TickKey = (TickKind, [i32; 3], u16);
type Waiting = FxHashMap<ChunkPos, Vec<Scheduled>>;

/// The name of pending ticks in saved chunks.
const TICKS: [(&str, TickKind); 2] = [("fluid_ticks", TickKind::Fluid), ("block_ticks", TickKind::Block)];

fn by_chunk(scheduled: &BinaryHeap<Reverse<Scheduled>>) -> Waiting {
    let mut out = Waiting::default();
    for Reverse(tick) in scheduled {
        let [x, _, z] = tick.cell;
        out.entry(ChunkPos::new(x >> 4, z >> 4)).or_default().push(*tick);
    }
    out
}

pub struct World {
    pub data: &'static GameData,
    pub dim: Dim,
    pub pool: Arc<Pool>,
    storage: Arc<Storage>,
    generator: Arc<Generator>,
    events: Sender<Event>,
    slots: FxHashMap<ChunkPos, Slot>,
    in_flight: usize,
    xray: Option<Arc<AntiXray>>,
    threshold: Option<usize>,
    level: u32,
    biome_count: usize,
    pub tick: u64,
    changed: Vec<ChunkPos>,
    relight: FxHashMap<ChunkPos, Vec<BlockPos>>,
    scheduled: BinaryHeap<Reverse<Scheduled>>,
    /// Cells for which a tick is already pending
    pending: FxHashSet<TickKey>,
    /// Ticks due right now that have not run yet
    batch: VecDeque<Scheduled>,
    batched: FxHashSet<TickKey>,
    sequence: u64,
    /// Reactions still to be processed, the next one is at the end.
    pub updates: Vec<Update>,
    /// Those that came up during the current one. They run before all others.
    pub fresh: Vec<Update>,
    pub block_events: VecDeque<BlockEvent>,
    /// Block of a portal, and all cells of this dimension that contain it, loaded or not
    pub portal: u16,
    pub portals: FxHashSet<BlockPos>,
    /// Loaded portals and gateways of the End
    pub rifts: FxHashMap<BlockPos, Rift>,
    /// Role of every block in redstone circuits
    pub parts: Vec<Part>,
    /// Blocks pistons are moving right now
    pub moving: FxHashMap<BlockPos, Moving>,
    /// Number of players looking into trapped chests
    pub watched: FxHashMap<BlockPos, u8>,
    /// Jukeboxes and the tick at which their song ends
    pub songs: FxHashMap<BlockPos, u64>,
    /// What comparators read from item frames, by cell and side of the wall
    pub frames: FxHashMap<(BlockPos, usize), u8>,
    /// What comparators read from the carts on detector rails
    pub loads: FxHashMap<BlockPos, u8>,
    /// Blocks that pistons broke, their loot is still to come
    pub shattered: Vec<(BlockPos, u16, Option<BlockEntity>)>,
    /// When redstone torches went out recently
    pub burnouts: VecDeque<(BlockPos, u64)>,
    /// Block ticks or piston movements are running right now.
    pub handling: bool,
    /// Hoppers and the tick from which on they may move something again
    pub hoppers: FxHashMap<BlockPos, u64>,
    pub daylight: FxHashSet<BlockPos>,
    /// Crafters with an open mouth and when they close it
    pub chewing: Vec<(BlockPos, u64)>,
    /// Sculk sensors and shriekers with what is on its way to them
    pub sensors: FxHashMap<BlockPos, Option<Heard>>,
    /// Blocks that swallow vibrations, and those on which nobody makes a sound
    pub wool: BlockSet,
    pub soft: BlockSet,
    /// What sculk sensors could hear since the last tick
    pub vibrations: Vec<Vibration>,
    pub effects: Vec<Effect>,
    pub generated: u64,
    /// Chunks that became complete or were unloaded since the last retrieval
    pub arrived: Vec<ChunkPos>,
    /// Freshly generated chunks still lacking their first animals
    pub newborn: FxHashSet<ChunkPos>,
    pub gone: Vec<ChunkPos>,
    /// It is raining, wherever the biome allows it.
    pub raining: bool,
    /// Where fire may spread
    pub embers: Embers,
    /// Campfires that may have something on them
    pub hearths: FxHashSet<BlockPos>,
    /// Hives and nests
    pub hives: FxHashSet<BlockPos>,
}

/// Returns the entities of a chunk that are to be saved.
pub type Loose<'a> = &'a dyn Fn(ChunkPos) -> Vec<Nbt>;

pub struct Setup {
    pub dim: Dim,
    pub storage: Arc<Storage>,
    pub generator: Arc<Generator>,
    pub events: Sender<Event>,
    pub pool: Arc<Pool>,
    pub xray: Option<Arc<AntiXray>>,
    pub threshold: Option<usize>,
    pub level: u32,
}

impl World {
    pub fn new(data: &'static GameData, setup: Setup) -> Self {
        Self {
            data,
            dim: setup.dim,
            pool: setup.pool,
            storage: setup.storage,
            generator: setup.generator,
            events: setup.events,
            slots: FxHashMap::default(),
            in_flight: 0,
            xray: setup.xray,
            threshold: setup.threshold,
            level: setup.level,
            biome_count: data.registry("minecraft:worldgen/biome").len(),
            tick: 0,
            changed: Vec::new(),
            relight: FxHashMap::default(),
            scheduled: BinaryHeap::new(),
            pending: FxHashSet::default(),
            batch: VecDeque::new(),
            batched: FxHashSet::default(),
            sequence: 0,
            updates: Vec::new(),
            fresh: Vec::new(),
            block_events: VecDeque::new(),
            portal: data.block_id("nether_portal").unwrap_or(0),
            portals: FxHashSet::default(),
            rifts: FxHashMap::default(),
            parts: redstone::parts(data),
            moving: FxHashMap::default(),
            watched: FxHashMap::default(),
            songs: FxHashMap::default(),
            frames: FxHashMap::default(),
            loads: FxHashMap::default(),
            shattered: Vec::new(),
            burnouts: VecDeque::new(),
            handling: false,
            hoppers: FxHashMap::default(),
            daylight: FxHashSet::default(),
            chewing: Vec::new(),
            sensors: FxHashMap::default(),
            wool: data.block_set("occludes_vibration_signals"),
            soft: data.block_set("dampens_vibrations"),
            vibrations: Vec::new(),
            effects: Vec::new(),
            generated: 0,
            arrived: Vec::new(),
            newborn: FxHashSet::default(),
            gone: Vec::new(),
            raining: false,
            embers: Embers::default(),
            hearths: FxHashSet::default(),
            hives: FxHashSet::default(),
        }
    }

    /// World of 3 × 3 empty chunks for tests. Nothing in it happens in the background.
    #[cfg(test)]
    pub fn lab(data: &'static GameData, name: &str) -> Self {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/lab").join(name);
        let setup = Setup {
            dim: Dim::Overworld,
            storage: Arc::new(Storage::open(&root).expect("folder")),
            generator: Arc::new(Generator::flat(data, "stone").expect("layers")),
            events: crossbeam_channel::unbounded().0,
            pool: Arc::new(Pool::idle()),
            xray: None,
            threshold: None,
            level: 0,
        };
        let mut world = Self::new(data, setup);
        for i in 0..9 {
            let pos = ChunkPos::new(i % 3 - 1, i / 3 - 1);
            let mut slot = Slot::new(0);
            slot.stage = Stage::Full(Box::new(Live::new(Arc::new(Chunk::empty(pos, 0)), false, 0)));
            world.slots.insert(pos, slot);
        }
        world
    }

    /// Empty world as a placeholder while the real one is needed elsewhere.
    pub fn detached(&self) -> Self {
        let setup = Setup {
            dim: self.dim,
            storage: self.storage.clone(),
            generator: self.generator.clone(),
            events: self.events.clone(),
            pool: Arc::new(Pool::idle()),
            xray: None,
            threshold: self.threshold,
            level: self.level,
        };
        Self { tick: self.tick, ..Self::new(self.data, setup) }
    }

    // ---- Access -----------------------------------------------------------------

    pub fn live(&self, pos: ChunkPos) -> Option<&Live> {
        match &self.slots.get(&pos)?.stage {
            Stage::Full(live) => Some(live),
            _ => None,
        }
    }

    pub fn live_mut(&mut self, pos: ChunkPos) -> Option<&mut Live> {
        match &mut self.slots.get_mut(&pos)?.stage {
            Stage::Full(live) => Some(live),
            _ => None,
        }
    }

    pub fn is_loaded(&self, pos: ChunkPos) -> bool {
        self.live(pos).is_some()
    }

    /// Block state, `None` in chunks that are not loaded.
    #[inline]
    pub fn get(&self, pos: BlockPos) -> Option<u16> {
        self.live(ChunkPos::of(pos)).map(|live| live.chunk.get(pos.x, pos.y, pos.z))
    }

    /// Like [`Self::get`], anything not loaded counts as air.
    #[inline]
    pub fn block(&self, pos: BlockPos) -> u16 {
        self.get(pos).unwrap_or(0)
    }

    pub fn entity(&self, pos: BlockPos) -> Option<&BlockEntity> {
        self.live(ChunkPos::of(pos))?.chunk.block_entities.get(&Chunk::entity_key(pos))
    }

    /// Mutable access to block entities. Marks the chunk as changed.
    pub fn entity_mut(&mut self, pos: BlockPos) -> Option<&mut BlockEntity> {
        self.measure(pos);
        let live = self.live_mut(ChunkPos::of(pos))?;
        let key = Chunk::entity_key(pos);
        if !live.chunk.block_entities.contains_key(&key) {
            return None;
        }
        live.version += 1;
        Arc::make_mut(&mut live.chunk).block_entities.get_mut(&key)
    }

    pub fn set_entity(&mut self, pos: BlockPos, entity: BlockEntity) {
        let key = Chunk::entity_key(pos);
        if let Some(live) = self.live_mut(ChunkPos::of(pos)) {
            live.version += 1;
            Arc::make_mut(&mut live.chunk).block_entities.insert(key, entity);
        }
        self.touch_entity(pos);
        self.measure(pos);
    }

    /// Lets comparators look again if they can read this block.
    pub fn measure(&mut self, pos: BlockPos) {
        let known = matches!(self.fresh.last(), Some(Update::Measure(last)) if *last == pos);
        if !known && self.data.block(self.block(pos)).measurable {
            self.fresh.push(Update::Measure(pos));
        }
    }

    /// Makes clients reload the visible block entity of a block.
    pub fn touch_entity(&mut self, pos: BlockPos) {
        let chunk = ChunkPos::of(pos);
        if let Some(live) = self.live_mut(chunk) {
            live.entity_changes.push(Chunk::entity_key(pos));
            let stale = [live.encoding.as_mut(), live.encoded.as_mut().map(|e| &mut e.stale)];
            stale.into_iter().flatten().for_each(|list| list.push(Chunk::entity_key(pos)));
            self.changed.push(chunk);
        }
    }

    /// Notes that something worth saving has happened in this chunk.
    pub fn touch(&mut self, pos: ChunkPos) {
        if let Some(live) = self.live_mut(pos) {
            live.version += 1;
        }
    }

    /// Sets a block without neighbor updates. Returns the previous state.
    pub fn set(&mut self, pos: BlockPos, state: u16) -> Option<u16> {
        if !self.dim.holds(pos.y) {
            return None;
        }
        let data = self.data;
        let chunk_pos = ChunkPos::of(pos);
        let live = self.live_mut(chunk_pos)?;
        if live.chunk.get(pos.x, pos.y, pos.z) == state {
            return Some(state);
        }
        let key = Chunk::entity_key(pos);
        live.version += 1;
        live.record(key);
        let chunk = Arc::make_mut(&mut live.chunk);
        let old = chunk.set(data, pos.x, pos.y, pos.z, state);
        let (before, after) = (data.block(old), data.block(state));
        if before.block_entity != after.block_entity || before.name != after.name && after.block_entity >= 0 {
            let old = chunk.block_entities.remove(&key);
            if after.block_entity >= 0 {
                // Aged copper chests and similar changes keep their content.
                let same_kind = before.block_entity == after.block_entity;
                let entity = old.filter(|_| same_kind).unwrap_or_else(|| BlockEntity::fresh(after.short_name()));
                chunk.block_entities.insert(key, entity);
            }
            self.hearths.remove(&pos);
            self.hives.remove(&pos);
            self.rifts.remove(&pos);
            if let Some(rift) = Rift::of(after.short_name()) {
                self.rifts.insert(pos, rift);
            }
            match self.entity(pos) {
                Some(BlockEntity::Hearth(_)) => _ = self.hearths.insert(pos),
                Some(BlockEntity::Hive(_)) => _ = self.hives.insert(pos),
                _ => {}
            }
        }
        self.changed.push(chunk_pos);
        if data.block_of[usize::from(state)] == self.portal {
            self.portals.insert(pos);
        } else if data.block_of[usize::from(old)] == self.portal {
            self.portals.remove(&pos);
        }
        let (old_i, new_i) = (usize::from(old), usize::from(state));
        if data.dampening[old_i] != data.dampening[new_i] || data.emission[old_i] != data.emission[new_i] {
            self.relight.entry(chunk_pos).or_default().push(pos);
        }
        if self.xray.is_some() && data.has(old, state_flags::FULL_OPAQUE) && !data.has(state, state_flags::FULL_OPAQUE)
        {
            self.reveal(pos);
        }
        self.react(pos, old, state);
        Some(old)
    }

    /// Tells clients the true blocks around an exposed cell.
    fn reveal(&mut self, pos: BlockPos) {
        let Some(xray) = self.xray.clone() else { return };
        for side in around(pos) {
            if self.get(side).is_some_and(|state| xray.hides(state)) {
                let chunk = ChunkPos::of(side);
                if let Some(live) = self.live_mut(chunk) {
                    live.record(Chunk::entity_key(side));
                    self.changed.push(chunk);
                }
            }
        }
    }

    /// Sets a block and reports it to the block itself and its neighbors.
    pub fn place(&mut self, pos: BlockPos, state: u16) -> Option<u16> {
        let old = self.set(pos, state)?;
        if old != state {
            self.fresh.push(Update::Shape(pos));
            self.fresh.extend(around(pos).map(Update::Near));
        }
        Some(old)
    }

    /// Schedules a block tick. If one is already pending for this cell, that one stays.
    pub fn schedule(&mut self, pos: BlockPos, delay: u64, kind: TickKind) {
        self.schedule_first(pos, delay, kind, 0);
    }

    /// Like [`Self::schedule`]. Among ticks due at the same time, those with the lowest `urgency` come first.
    pub fn schedule_first(&mut self, pos: BlockPos, delay: u64, kind: TickKind, urgency: i8) {
        let block = if kind == TickKind::Block { self.data.block_of[usize::from(self.block(pos))] } else { 0 };
        let tick = Scheduled {
            due: self.tick + delay,
            urgency,
            sequence: self.sequence + 1,
            kind,
            cell: [pos.x, pos.y, pos.z],
            block,
        };
        if self.pending.insert(tick.key()) {
            self.sequence += 1;
            self.scheduled.push(Reverse(tick));
        }
    }

    fn block_tick(&self, pos: BlockPos) -> TickKey {
        (TickKind::Block, [pos.x, pos.y, pos.z], self.data.block_of[usize::from(self.block(pos))])
    }

    /// Is a later tick already pending for the block here?
    pub fn awaits_tick(&self, pos: BlockPos) -> bool {
        self.pending.contains(&self.block_tick(pos))
    }

    /// Will the block here still get its turn in this very tick?
    pub fn ticks_now(&self, pos: BlockPos) -> bool {
        self.batched.contains(&self.block_tick(pos))
    }

    /// Picks out the ticks that are due now, at most `limit`.
    pub fn collect_due(&mut self, limit: usize) {
        while self.batch.len() < limit && self.scheduled.peek().is_some_and(|next| next.0.due <= self.tick) {
            let Some(Reverse(tick)) = self.scheduled.pop() else { break };
            self.pending.remove(&tick.key());
            self.batched.insert(tick.key());
            self.batch.push_back(tick);
        }
    }

    /// Next of the collected ticks. Skips those whose block has disappeared in the meantime.
    pub fn next_due(&mut self) -> Option<(BlockPos, TickKind)> {
        loop {
            let tick = self.batch.pop_front()?;
            self.batched.remove(&tick.key());
            let pos = BlockPos::new(tick.cell[0], tick.cell[1], tick.cell[2]);
            if tick.kind == TickKind::Fluid || self.block_id_at(pos) == tick.block {
                return Some((pos, tick.kind));
            }
        }
    }

    pub fn scheduled(&self) -> usize {
        self.scheduled.len()
    }

    /// Resumes the ticks saved with a chunk.
    pub fn resume_ticks(&mut self, pos: ChunkPos) {
        let Some(extra) = self.live(pos).and_then(|live| live.chunk.extra.clone()) else { return };
        for (key, kind) in TICKS {
            // Freshly generated chunks list only the places.
            if let Some(Nbt::IntArray(places)) = extra.get(key) {
                for [x, y, z] in places.as_chunks().0 {
                    self.schedule_first(BlockPos::new(*x, *y, *z), 1, kind, 0);
                }
            }
            for tick in extra.list(key).unwrap_or_default().iter().filter_map(Nbt::as_compound) {
                let (Some(x), Some(y), Some(z)) = (tick.int("x"), tick.int("y"), tick.int("z")) else { continue };
                let at = BlockPos::new(x as i32, y as i32, z as i32);
                if ChunkPos::of(at) == pos {
                    let urgency = tick.int("p").unwrap_or(0).clamp(-3, 3) as i8;
                    self.schedule_first(at, tick.int("t").unwrap_or(0).clamp(1, 72_000) as u64, kind, urgency);
                }
            }
        }
    }

    /// Pending ticks of a chunk in the game's format.
    fn ticks_to_nbt(&self, chunk: &Chunk, wanted: TickKind, waiting: &Waiting) -> Vec<Nbt> {
        let mut ticks: Vec<_> = waiting.get(&chunk.pos).into_iter().flatten().filter(|t| t.kind == wanted).collect();
        ticks.sort_unstable();
        let mut seen = FxHashSet::default();
        ticks.retain(|tick| seen.insert(tick.key()));
        let entry = |Scheduled { due, urgency, cell: [x, y, z], block: id, .. }: &Scheduled| {
            let block = self.data.block(chunk.get(*x, *y, *z));
            let name = match (wanted, block.short_name()) {
                (TickKind::Block, _) => &*self.data.blocks[usize::from(*id)].name,
                (_, "lava") if chunk.get(*x, *y, *z) == block.default_state => "minecraft:lava",
                (_, "lava") => "minecraft:flowing_lava",
                (_, "water") if chunk.get(*x, *y, *z) != block.default_state => "minecraft:flowing_water",
                _ => "minecraft:water",
            };
            let delay = due.saturating_sub(self.tick) as i32;
            let tick = Compound::new().with("i", name).with("p", i32::from(*urgency)).with("t", delay);
            tick.with("x", *x).with("y", *y).with("z", *z)
        };
        ticks.into_iter().map(|tick| entry(tick).into()).collect()
    }

    // ---- Loading and unloading ----------------------------------------------------

    /// Lets go of what has become entities and pending ticks after loading. When saving, it is
    /// collected anew, and until then it would take more memory than the blocks.
    pub fn unpack(&mut self, pos: ChunkPos) {
        let Some(live) = self.live_mut(pos) else { return };
        let packed = |key: &str| key == LOOSE || TICKS.iter().any(|(ticks, _)| *ticks == key);
        if live.chunk.extra.as_ref().is_some_and(|extra| extra.0.iter().any(|(key, _)| packed(key))) {
            let chunk = Arc::make_mut(&mut live.chunk);
            let mut extra = chunk.extra.take().map_or_else(Default::default, Arc::unwrap_or_clone);
            extra.0.retain(|(key, _)| !packed(key));
            extra.0.shrink_to_fit();
            chunk.extra = (!extra.0.is_empty()).then(|| Arc::new(extra));
        }
    }

    pub fn retain(&mut self, pos: ChunkPos) {
        let tick = self.tick;
        self.slots.entry(pos).or_insert_with(|| Slot::new(tick)).refs += 1;
    }

    /// Registers a player near this chunk (`1`) or unregisters them (`-1`).
    pub fn simulate(&mut self, pos: ChunkPos, change: i32) {
        let tick = self.tick;
        self.slots.entry(pos).or_insert_with(|| Slot::new(tick)).active += change;
    }

    pub fn release(&mut self, pos: ChunkPos) {
        if let Some(slot) = self.slots.get_mut(&pos) {
            slot.refs = slot.refs.saturating_sub(1);
            if slot.refs == 0 {
                slot.wanted = false;
                slot.idle_since = self.tick;
            }
        }
    }

    fn max_in_flight(&self) -> usize {
        self.pool.threads() * 12
    }

    /// Requests a complete chunk. `true` as soon as it is ready.
    pub fn request(&mut self, pos: ChunkPos) -> bool {
        let tick = self.tick;
        let slot = self.slots.entry(pos).or_insert_with(|| Slot::new(tick));
        if matches!(slot.stage, Stage::Full(_)) {
            slot.idle_since = tick;
            return true;
        }
        if slot.wanted && slot.started {
            return false;
        }
        slot.wanted = true;
        // Trigger all nine, even if one still has to wait.
        let mut started = true;
        for i in 0..9 {
            started &= self.start_loading(pos.offset(i % 3 - 1, i / 3 - 1));
        }
        if let Some(slot) = self.slots.get_mut(&pos) {
            slot.started = started;
        }
        self.start_light(pos);
        false
    }

    /// `true` if the chunk is loaded or is currently being loaded.
    fn start_loading(&mut self, pos: ChunkPos) -> bool {
        let tick = self.tick;
        let free = self.in_flight < self.max_in_flight();
        let slot = self.slots.entry(pos).or_insert_with(|| Slot::new(tick));
        if !matches!(slot.stage, Stage::Absent) {
            return true;
        }
        if !free {
            return false;
        }
        slot.stage = Stage::Loading;
        slot.idle_since = tick;
        self.in_flight += 1;
        let dim = self.dim;
        let (data, storage, generator, events) =
            (self.data, self.storage.clone(), self.generator.clone(), self.events.clone());
        self.pool.spawn(Priority::Normal, move || {
            // Reports a result even if the generation crashes.
            let mut guard = Report { dim, pos, events: Some(events) };
            let (chunk, stored) = match storage.load_chunk(data, dim, pos) {
                Loaded::Chunk(chunk) => (chunk, true),
                Loaded::Missing => (Box::new(generator.generate(data, pos)), false),
                Loaded::Damaged(message) => {
                    error!("{message}. The chunk will be regenerated.");
                    (Box::new(generator.generate(data, pos)), false)
                }
            };
            guard.send(Done::Loaded { pos, chunk, stored });
        });
        true
    }

    /// Neighbors of this chunk have to check their surroundings again.
    fn unsettle(&mut self, pos: ChunkPos) {
        for i in 0..9 {
            if let Some(slot) = self.slots.get_mut(&pos.offset(i % 3 - 1, i / 3 - 1)) {
                slot.started = false;
            }
        }
    }

    fn chunk_at(&self, pos: ChunkPos) -> Option<&Arc<Chunk>> {
        match &self.slots.get(&pos)?.stage {
            Stage::Raw(chunk) | Stage::Lighting(chunk) => Some(chunk),
            Stage::Full(live) => Some(&live.chunk),
            Stage::Absent | Stage::Loading => None,
        }
    }

    /// Sum of the change counters around a chunk. If it changes during the light calculation, its
    /// snapshot was outdated.
    fn stamp(&self, pos: ChunkPos) -> u64 {
        (0..9).filter_map(|i| self.live(pos.offset(i % 3 - 1, i / 3 - 1))).map(|live| live.version).sum()
    }

    fn start_light(&mut self, pos: ChunkPos) {
        if !self.slots.get(&pos).is_some_and(|s| s.wanted && matches!(s.stage, Stage::Raw(_))) {
            return;
        }
        let mut area: Vec<Arc<Chunk>> = Vec::with_capacity(9);
        for i in 0..9 {
            match self.chunk_at(pos.offset(i % 3 - 1, i / 3 - 1)) {
                Some(chunk) => area.push(chunk.clone()),
                None => return,
            }
        }
        let stamp = self.stamp(pos);
        if let Some(slot) = self.slots.get_mut(&pos) {
            slot.stage = Stage::Lighting(area[4].clone());
        }
        let (dim, data, events) = (self.dim, self.data, self.events.clone());
        self.pool.spawn(Priority::High, move || {
            let mut guard = Report { dim, pos, events: Some(events) };
            let light = light::light_chunk(data, std::array::from_fn(|i| &*area[i]));
            drop(area);
            guard.send(Done::Lit { pos, light: Box::new(light), stamp });
        });
    }

    fn start_encode(&mut self, pos: ChunkPos) {
        let sides = [(-1, 0), (1, 0), (0, -1), (0, 1)].map(|(x, z)| self.chunk_at(pos.offset(x, z)).cloned());
        let Some(live) = self.live_mut(pos).filter(|live| live.encoding.is_none()) else { return };
        live.encoding = Some(Vec::new());
        let chunk = live.chunk.clone();
        let (dim, data, events, xray) = (self.dim, self.data, self.events.clone(), self.xray.clone());
        let (threshold, level, biomes) = (self.threshold, self.level, self.biome_count);
        self.pool.spawn(Priority::High, move || {
            let mut guard = Report { dim, pos, events: Some(events) };
            let mut payload = Vec::with_capacity(48 * 1024);
            let sides = sides.each_ref().map(|s| s.as_deref());
            chunk::encode_chunk(data, &chunk, sides, xray.as_deref(), biomes, &mut payload);
            let mut out = bytes::BytesMut::with_capacity(16 * 1024);
            match FrameEncoder::new(threshold, level).encode(&payload, &mut out) {
                Ok(()) => guard.send(Done::Encoded { pos, bytes: Bytes::copy_from_slice(&out) }),
                Err(e) => error!("Chunk {},{} cannot be encoded: {e:?}", pos.x, pos.z),
            }
        });
    }

    fn start_save(&mut self, pos: ChunkPos, loose: Loose<'_>, waiting: &Waiting) {
        let tick = self.tick;
        let Some(live) = self.live_mut(pos).filter(|live| !live.saving && live.version != live.saved) else {
            return;
        };
        live.saving = true;
        live.last_save = tick;
        live.saved_ticks = waiting.contains_key(&pos);
        let (mut chunk, version) = (live.chunk.clone(), live.version);
        // What is currently moving is added fresh and replaces the state from loading.
        let [fluids, blocks] = TICKS.map(|(key, kind)| (key, self.ticks_to_nbt(&chunk, kind, waiting)));
        let fresh = [(LOOSE, loose(pos)), fluids, blocks];
        let known = |key: &str| chunk.extra.as_ref().is_some_and(|extra| extra.get(key).is_some());
        if fresh.iter().any(|(key, list)| !list.is_empty() || known(key)) {
            let chunk = Arc::make_mut(&mut chunk);
            let mut extra = chunk.extra.take().map_or_else(Default::default, Arc::unwrap_or_clone);
            for (key, list) in fresh {
                extra.0.retain(|(old, _)| old != key);
                if !list.is_empty() {
                    extra.put(key, list);
                }
            }
            chunk.extra = Some(Arc::new(extra));
        }
        let (dim, data, storage, events) = (self.dim, self.data, self.storage.clone(), self.events.clone());
        self.pool.spawn(Priority::Low, move || {
            let result = storage.save_chunk(data, &chunk, tick as i64).map_err(|e| e.to_string());
            let _ = events.send(Event::World(dim, Done::Saved { pos, version, result }));
        });
    }

    /// Inserts the result of a background job.
    pub fn finish(&mut self, done: Done) {
        match done {
            Done::Loaded { pos, chunk, stored } => {
                self.in_flight -= 1;
                self.generated += u64::from(!stored);
                if !stored && matches!(*self.generator, Generator::Terrain(_)) {
                    self.newborn.insert(pos);
                }
                let tick = self.tick;
                let Some(slot) = self.slots.get_mut(&pos) else { return };
                let lit = chunk.lit;
                let chunk = Arc::new(*chunk);
                slot.stage =
                    if lit { Stage::Full(Box::new(Live::new(chunk, stored, tick))) } else { Stage::Raw(chunk) };
                let wanted = slot.wanted;
                if lit {
                    self.arrived.push(pos);
                }
                if lit && wanted {
                    self.start_encode(pos);
                }
                for i in 0..9 {
                    self.start_light(pos.offset(i % 3 - 1, i / 3 - 1));
                }
            }
            Done::Lit { pos, light, stamp } => {
                let current = self.stamp(pos);
                let tick = self.tick;
                let Some(slot) = self.slots.get_mut(&pos) else { return };
                let Stage::Lighting(chunk) = &slot.stage else { return };
                if current != stamp {
                    slot.stage = Stage::Raw(chunk.clone());
                    self.start_light(pos);
                    return;
                }
                let mut chunk = chunk.clone();
                let target = Arc::make_mut(&mut chunk);
                target.light = *light;
                target.lit = true;
                slot.stage = Stage::Full(Box::new(Live::new(chunk, false, tick)));
                let wanted = slot.wanted;
                self.arrived.push(pos);
                if wanted {
                    self.start_encode(pos);
                }
            }
            Done::Encoded { pos, bytes } => {
                let used = self.tick;
                if let Some(live) = self.live_mut(pos)
                    && let Some(stale) = live.encoding.take()
                {
                    live.encoded = (stale.len() <= MAX_STALE).then_some(Encoded { bytes, stale, used });
                }
            }
            Done::Saved { pos, version, result } => {
                if let Some(live) = self.live_mut(pos) {
                    live.saving = false;
                    match result {
                        Ok(()) => live.saved = version,
                        Err(e) => error!("Chunk {},{} not saved: {e}", pos.x, pos.z),
                    }
                }
            }
            Done::Failed { pos } => {
                // The chunk is requested again when it is next needed.
                self.unsettle(pos);
                if let Some(slot) = self.slots.get_mut(&pos) {
                    match &mut slot.stage {
                        Stage::Loading => {
                            slot.stage = Stage::Absent;
                            self.in_flight -= 1;
                        }
                        Stage::Lighting(chunk) => slot.stage = Stage::Raw(chunk.clone()),
                        Stage::Full(live) => live.encoding = None,
                        Stage::Absent | Stage::Raw(_) => {}
                    }
                }
            }
        }
    }

    /// Finished chunk packet including additions, or `None` while it is being worked on.
    pub fn packet(&mut self, pos: ChunkPos) -> Option<(Bytes, Vec<Vec<u8>>)> {
        let tick = self.tick;
        let live = self.live_mut(pos)?;
        if live.encoded.as_ref().is_some_and(|e| e.stale.len() > MAX_STALE) {
            live.encoded = None;
        }
        let Some(encoded) = &mut live.encoded else {
            self.start_encode(pos);
            return None;
        };
        encoded.used = tick;
        if encoded.stale.is_empty() {
            return Some((encoded.bytes.clone(), Vec::new()));
        }
        encoded.stale.sort_unstable();
        encoded.stale.dedup();
        let (bytes, stale) = (encoded.bytes.clone(), encoded.stale.clone());
        let mut updates = Vec::new();
        let live = self.live(pos)?;
        block_updates(self.data, &live.chunk, &stale, &mut updates);
        entity_updates(self.data, &live.chunk, &stale, &mut updates);
        Some((bytes, updates))
    }

    /// Updates the light and returns the change packets of this tick per chunk.
    pub fn collect_changes(&mut self) -> Vec<(ChunkPos, Vec<Vec<u8>>)> {
        self.update_light();
        let mut changed = std::mem::take(&mut self.changed);
        changed.sort_unstable();
        changed.dedup();
        let data = self.data;
        let mut out = Vec::new();
        for pos in &changed {
            let Some(live) = self.live_mut(*pos) else { continue };
            let mut packets = Vec::new();
            let mut changes = std::mem::take(&mut live.changes);
            changes.sort_unstable();
            changes.dedup();
            block_updates(data, &live.chunk, &changes, &mut packets);
            entity_updates(data, &live.chunk, &std::mem::take(&mut live.entity_changes), &mut packets);
            if !packets.is_empty() && !live.viewers.is_empty() {
                out.push((*pos, packets));
            }
        }
        changed.clear();
        self.changed = changed;
        out
    }

    fn update_light(&mut self) {
        for (center, changes) in std::mem::take(&mut self.relight) {
            let keys: [ChunkPos; 9] = std::array::from_fn(|i| center.offset(i as i32 % 3 - 1, i as i32 / 3 - 1));
            let slots = self.slots.get_disjoint_mut(keys.each_ref());
            let mut versions: [Option<&mut u64>; 9] = Default::default();
            let mut chunks: [Option<&mut Arc<Chunk>>; 9] = Default::default();
            for (i, slot) in slots.into_iter().enumerate() {
                if let Some(Slot { stage: Stage::Full(live), .. }) = slot {
                    let live = &mut **live;
                    chunks[i] = Some(&mut live.chunk);
                    versions[i] = Some(&mut live.version);
                }
            }
            let mut region = Region { center, chunks, touched: 0 };
            light::update(self.data, &mut region, &changes);
            let touched = region.touched;
            for (i, version) in versions.into_iter().enumerate() {
                if touched >> i & 1 != 0
                    && let Some(version) = version
                {
                    *version += 1;
                }
            }
        }
    }

    /// Saves due chunks and unloads unused ones. Once per second.
    pub fn maintain(&mut self, autosave: u64, unload_after: u64, loose: Loose<'_>) {
        self.generator.rest();
        let tick = self.tick;
        let mut save = Vec::new();
        let mut remove = Vec::new();
        // Only sorted if there is something to save or unload.
        let mut waiting: Option<Waiting> = None;
        for (pos, slot) in &mut self.slots {
            let idle = slot.refs == 0 && slot.active <= 0 && tick.saturating_sub(slot.idle_since) >= unload_after;
            match &mut slot.stage {
                Stage::Full(live) => {
                    if live.encoded.as_ref().is_some_and(|e| tick - e.used > 600) {
                        live.encoded = None;
                    }
                    if idle && live.version == live.saved && !live.saved_ticks {
                        let waiting = waiting.get_or_insert_with(|| by_chunk(&self.scheduled));
                        // If something is still flowing or falling here, it should continue later.
                        live.version += u64::from(waiting.contains_key(pos));
                    }
                    let clean = live.version == live.saved;
                    if idle && clean && !live.saving && live.encoding.is_none() {
                        remove.push(*pos);
                    } else if !clean && !live.saving && (idle || tick - live.last_save >= autosave) {
                        save.push((live.last_save, *pos));
                    }
                }
                Stage::Absent | Stage::Raw(_) if idle => remove.push(*pos),
                _ => {}
            }
        }
        for pos in remove {
            if let Some(Slot { stage: Stage::Full(_), .. }) = self.slots.remove(&pos) {
                self.gone.push(pos);
            }
            self.unsettle(pos);
        }
        if save.is_empty() {
            return;
        }
        let waiting = waiting.unwrap_or_else(|| by_chunk(&self.scheduled));
        // Oldest first and only as much as leaves the workers free for players.
        save.sort_unstable_by_key(|(last, pos)| (*last, *pos));
        for (_, pos) in save.into_iter().take(self.pool.threads() * 40) {
            self.start_save(pos, loose, &waiting);
        }
    }

    /// Queues the saving of all changed chunks and states their number.
    pub fn save_all(&mut self, loose: Loose<'_>) -> usize {
        let open: Vec<ChunkPos> = self
            .slots
            .iter()
            .filter(|(_, slot)| matches!(&slot.stage, Stage::Full(live) if live.version != live.saved && !live.saving))
            .map(|(pos, _)| *pos)
            .collect();
        let waiting = by_chunk(&self.scheduled);
        open.iter().for_each(|pos| self.start_save(*pos, loose, &waiting));
        open.len()
    }

    pub fn unsaved(&self) -> usize {
        let dirty = |slot: &&Slot| matches!(&slot.stage, Stage::Full(live) if live.version != live.saved);
        self.slots.values().filter(dirty).count()
    }

    pub fn stats(&self) -> WorldStats {
        let mut stats = WorldStats { pending: self.in_flight, ..WorldStats::default() };
        for slot in self.slots.values() {
            if let Stage::Full(live) = &slot.stage {
                stats.full += 1;
                stats.memory += live.chunk.memory();
                stats.cached += live.encoded.as_ref().map_or(0, |e| e.bytes.len());
            }
        }
        stats
    }

    /// All complete chunks near players.
    pub fn simulated(&self, out: &mut Vec<ChunkPos>) {
        out.clear();
        let live = |slot: &Slot| slot.active > 0 && matches!(slot.stage, Stage::Full(_));
        out.extend(self.slots.iter().filter(|(_, slot)| live(slot)).map(|(pos, _)| *pos));
        // Fixed order, so that the work is spread evenly over the ticks.
        out.sort_unstable();
    }

    pub fn is_simulated(&self, pos: ChunkPos) -> bool {
        self.slots.get(&pos).is_some_and(|slot| slot.active > 0 && matches!(slot.stage, Stage::Full(_)))
    }

    pub fn generator(&self) -> &Arc<Generator> {
        &self.generator
    }

    pub fn find_spawn(&self) -> BlockPos {
        self.generator.find_spawn()
    }

    /// Standing surface at this place: the space above the topmost solid block.
    pub fn surface(&self, x: i32, z: i32) -> Option<i32> {
        self.live(ChunkPos::new(x >> 4, z >> 4)).map(|live| live.chunk.top_y(x, z))
    }

    pub fn sync(&self) {
        if let Err(e) = self.storage.sync() {
            warning!("World files not written completely: {e}");
        }
    }
}

/// Sends an error message when dropped without a result.
struct Report {
    dim: Dim,
    pos: ChunkPos,
    events: Option<Sender<Event>>,
}

impl Report {
    fn send(&mut self, done: Done) {
        if let Some(events) = self.events.take() {
            let _ = events.send(Event::World(self.dim, done));
        }
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        let pos = self.pos;
        self.send(Done::Failed { pos });
    }
}

impl Live {
    fn new(chunk: Arc<Chunk>, stored: bool, tick: u64) -> Self {
        Self {
            chunk,
            version: 1,
            // Anything freshly generated counts as unsaved.
            saved: u64::from(stored),
            saving: false,
            last_save: tick,
            saved_ticks: false,
            encoding: None,
            encoded: None,
            viewers: Vec::new(),
            changes: Vec::new(),
            entity_changes: Vec::new(),
        }
    }

    fn record(&mut self, key: u32) {
        self.changes.push(key);
        if let Some(stale) = &mut self.encoding {
            stale.push(key);
        }
        if let Some(encoded) = &mut self.encoded {
            encoded.stale.push(key);
        }
    }
}

pub fn around(pos: BlockPos) -> [BlockPos; 6] {
    [
        pos.offset(-1, 0, 0),
        pos.offset(1, 0, 0),
        pos.offset(0, -1, 0),
        pos.offset(0, 1, 0),
        pos.offset(0, 0, -1),
        pos.offset(0, 0, 1),
    ]
}

/// Packets for changed cells: individually or bundled per section. Sorts `keys`.
fn block_updates(data: &GameData, chunk: &Chunk, keys: &[u32], out: &mut Vec<Vec<u8>>) {
    let ids = &data.packets.play_out;
    for group in keys.chunk_by(|a, b| a >> 12 == b >> 12) {
        let mut packet = Vec::with_capacity(16 + group.len() * 4);
        if let [key] = group {
            let pos = chunk.entity_pos(*key);
            packet.varint(ids.block_update);
            packet.position(pos);
            packet.varint(i32::from(chunk.get(pos.x, pos.y, pos.z)));
        } else {
            let section = (group[0] >> 12) as i32 + (MIN_Y >> 4);
            packet.varint(ids.section_blocks_update);
            let packed = (i64::from(chunk.pos.x) & 0x3F_FFFF) << 42
                | (i64::from(chunk.pos.z) & 0x3F_FFFF) << 20
                | i64::from(section) & 0xF_FFFF;
            packet.extend_from_slice(&packed.to_be_bytes());
            packet.varint(group.len() as i32);
            for key in group {
                let pos = chunk.entity_pos(*key);
                let place = (pos.x & 15) << 8 | (pos.z & 15) << 4 | pos.y & 15;
                packet.varlong(i64::from(chunk.get(pos.x, pos.y, pos.z)) << 12 | i64::from(place));
            }
        }
        out.push(packet);
    }
}

fn entity_updates(data: &GameData, chunk: &Chunk, keys: &[u32], out: &mut Vec<Vec<u8>>) {
    for key in keys {
        let Some(entity) = chunk.block_entities.get(key) else { continue };
        // Whoever opens a container sees its content, the rest does not show.
        let visible = match entity {
            BlockEntity::Sign(_) | BlockEntity::Shelf(_) | BlockEntity::Hearth(_) => true,
            BlockEntity::Other(tag) => tag.get("sherds").or(tag.get("patterns")).is_some(),
            _ => false,
        };
        if !visible {
            continue;
        }
        let pos = chunk.entity_pos(*key);
        let mut packet = Vec::new();
        packet.varint(data.packets.play_out.block_entity_data);
        packet.position(pos);
        packet.varint(data.block(chunk.get(pos.x, pos.y, pos.z)).block_entity);
        Nbt::Compound(entity.client_nbt()).write_network(&mut packet);
        out.push(packet);
    }
}
