//! The game loop: input, players, world and output 20 times per second.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use crossbeam_channel::{Receiver, bounded, select};
use parking_lot::{Mutex, RwLock};
use rc_data::{GameData, Rng};
use rc_protocol::crypto::hashed_seed;
use rc_protocol::{BlockPos, Compound, Text, Uuid, Write};
use rc_world::chunk::BlockEntity;
use rc_world::storage::Storage;
use rc_world::{ChunkPos, Dim, ItemStack};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::Event;
use crate::access::Access;
use crate::bars::Bars;
use crate::blocks::Tables;
use crate::commands::Source;
use crate::config::Config;
use crate::entity::{Entities, Kind};
use crate::functions::{Flow, Stash, Watches};
use crate::lair::Lair;
use crate::level::Level;
use crate::link;
use crate::maps::Maps;
use crate::mobs::block_at;
use crate::net::{self, Join, Shared};
use crate::packets::{self, Buf, game};
use crate::packs::Packs;
use crate::physics::MAX_UPDATES;
use crate::player::{GameMode, Player, Players, Relay};
use crate::plugins::Plugins;
use crate::pool::{Pool, Priority};
use crate::raid::Saga;
use crate::realm::Realm;
use crate::recipes::Recipes;
use crate::scores::Board;
use crate::spawning::{Census, Habitat, Lairs};
use crate::tracker::{Body, Tracker};
use crate::vibrations::{Stride, frequency};
use crate::view::{View, square};
use crate::world::{Effect, Pid, World};

pub const TICK: Duration = Duration::from_millis(50);
/// More joins per tick would noticeably slow down the loop.
const JOINS_PER_TICK: usize = 12;
const KEEP_ALIVE: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(30);
pub const OVERWORLD: &str = "minecraft:overworld";

/// Frequently used IDs from the registries.
pub struct Ids {
    pub player: i32,
    pub item: i32,
    pub falling_block: i32,
    pub tnt: i32,
    pub clock: i32,
    /// Type of each dimension
    pub dimensions: [i32; Dim::ALL.len()],
}

impl Ids {
    fn new(data: &GameData) -> Result<Self, String> {
        let find = |registry: &str, name: &str| {
            data.registry_id(registry, name).ok_or_else(|| format!("{registry}: {name} is missing from the game data"))
        };
        let entity = |name| find("minecraft:entity_type", name);
        Ok(Self {
            player: entity("minecraft:player")?,
            item: entity("minecraft:item")?,
            falling_block: entity("minecraft:falling_block")?,
            tnt: entity("minecraft:tnt")?,
            clock: find("minecraft:world_clock", OVERWORLD)?,
            dimensions: {
                let [overworld, nether, end] = Dim::ALL.map(|dim| find("minecraft:dimension_type", dim.name()));
                [overworld?, nether?, end?]
            },
        })
    }
}

/// ID of the bar with the server values. It only has to be unique per client.
const BOSS_BAR: Uuid = Uuid(0x5275_7374_4372_6166_7442_6f73_7342_6172);

/// Timing for `/tps` and `/mspt`.
pub struct Stats {
    /// Duration of the last ticks
    ticks: VecDeque<Duration>,
    /// Duration of 20 ticks each, including waiting time
    seconds: VecDeque<Duration>,
    mark: Instant,
    count: u32,
    pub started: Instant,
    /// Moving average per section of the tick in milliseconds
    phases: [f64; PHASES.len()],
}

/// Sections of a tick in the order in which they run.
const PHASES: [&str; 9] = [
    "Joins and chunks",
    "Extensions",
    "Input",
    "player",
    "World",
    "Entities",
    "Sending movement and blocks",
    "Sending view and chunks",
    "Windows and dispatch",
];

impl Stats {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            ticks: VecDeque::new(),
            seconds: VecDeque::new(),
            mark: now,
            count: 0,
            started: now,
            phases: [0.0; PHASES.len()],
        }
    }

    /// Records the time since `mark` and begins the next section.
    fn lap(&mut self, phase: usize, mark: &mut Instant) {
        let now = Instant::now();
        let spent = now.duration_since(std::mem::replace(mark, now)).as_secs_f64() * 1000.0;
        self.phases[phase] += (spent - self.phases[phase]) * 0.02;
    }

    pub fn phases(&self) -> [(&'static str, f64); PHASES.len()] {
        std::array::from_fn(|i| (PHASES[i], self.phases[i]))
    }

    fn record(&mut self, busy: Duration) {
        if self.ticks.len() >= 1200 {
            self.ticks.pop_front();
        }
        self.ticks.push_back(busy);
        self.count += 1;
        if self.count == 20 {
            self.count = 0;
            if self.seconds.len() >= 900 {
                self.seconds.pop_front();
            }
            self.seconds.push_back(self.mark.elapsed());
            self.mark = Instant::now();
        }
    }

    /// Ticks per second averaged over the last `seconds` seconds.
    pub fn tps(&self, seconds: usize) -> f64 {
        let recent = self.seconds.iter().rev().take(seconds);
        let (count, total) = recent.fold((0u32, Duration::ZERO), |(n, sum), d| (n + 1, sum + *d));
        if count == 0 { 20.0 } else { (f64::from(count) * 20.0 / total.as_secs_f64()).min(20.0) }
    }

    /// Mean, 95th percentile and maximum of the last `ticks` ticks in milliseconds.
    pub fn mspt(&self, ticks: usize) -> (f64, f64, f64) {
        let mut recent: Vec<f64> = self.ticks.iter().rev().take(ticks).map(|d| d.as_secs_f64() * 1000.0).collect();
        if recent.is_empty() {
            return (0.0, 0.0, 0.0);
        }
        recent.sort_unstable_by(f64::total_cmp);
        let at = |share: f64| recent[((recent.len() - 1) as f64 * share).round() as usize];
        (recent.iter().sum::<f64>() / recent.len() as f64, at(0.95), at(1.0))
    }
}

/// Writes player data in the background, for each player always the newest last.
pub struct Saves {
    storage: Arc<Storage>,
    pending: Mutex<FxHashMap<Uuid, Compound>>,
    shards: [Mutex<()>; 16],
}

impl Saves {
    fn put(self: &Arc<Self>, pool: &Pool, id: Uuid, state: Compound) {
        self.pending.lock().insert(id, state);
        let saves = self.clone();
        pool.spawn(Priority::Low, move || saves.write(id));
    }

    fn write(&self, id: Uuid) {
        // Lock first, then fetch the data: that way an older job can never overwrite the newer one.
        let _guard = self.shards[(id.0 % 16) as usize].lock();
        let Some(state) = self.pending.lock().remove(&id) else { return };
        if let Err(e) = self.storage.save_player(id, state) {
            crate::error!("Player data {id} not saved: {e}");
        }
    }
}

/// Move of an entity into another chunk, to be processed after sending.
pub struct Move {
    body: Body,
    id: i32,
    from: ChunkPos,
    to: ChunkPos,
}

/// Limits the effort for pathfinding per tick.
const MAX_ROUTES: u32 = 12;

pub struct Server {
    pub data: &'static GameData,
    pub tables: Tables,
    pub recipes: Recipes,
    pub config: Arc<Config>,
    pub access: Arc<RwLock<Access>>,
    pub net: Arc<Shared>,
    pub storage: Arc<Storage>,
    pub events: Receiver<Event>,
    pub world: World,
    /// The dimensions nobody is working on right now
    pub parked: Vec<Realm>,
    pub players: Players,
    pub entities: Entities,
    pub habitats: Vec<Habitat>,
    pub lairs: Lairs,
    pub census: Census,
    /// Creatures may still search for this many paths in this tick.
    pub routes: u32,
    pub saga: Saga,
    pub lair: Lair,
    pub tracker: Tracker,
    pub moves: Vec<Move>,
    pub level: Level,
    pub rng: Rng,
    pub plugins: Plugins,
    pub stats: Stats,
    pub ids: Ids,
    pub furnaces: FxHashSet<BlockPos>,
    /// Brewing stands in which something happens, and beacons with an effect
    pub stands: FxHashSet<BlockPos>,
    pub beacons: FxHashSet<BlockPos>,
    /// Monster spawners and the ticks until their next round
    pub spawners: FxHashMap<BlockPos, i32>,
    pub stop: Option<String>,
    pub dir: PathBuf,
    /// Reload scripts at the beginning of the next tick
    pub reload_plugins: bool,
    /// A hook of an extension is currently running.
    pub plugins_busy: bool,
    joining: VecDeque<Box<Join>>,
    /// Saved data of players who left recently. Newer than anything still coming from the disk.
    recent: FxHashMap<Uuid, (u64, Compound)>,
    saves: Arc<Saves>,
    pub simulated: Vec<ChunkPos>,
    next_entity: i32,
    pub tree: Vec<Buf>,
    /// Thorns that prick at the end of the tick: attacker, wearer, damage
    pub stings: Vec<(i32, i32, f32)>,
    pub maps: Maps,
    /// Hopper minecarts that want to take something in
    pub hungry: Vec<usize>,
    /// Carts with a command block whose turn has come
    pub callers: Vec<i32>,
    pub board: Board,
    /// Result of the last command, for `/execute store`
    pub outcome: i32,
    pub flow: Flow,
    pub packs: Packs,
    pub stash: Stash,
    pub bars: Bars,
    pub watches: Watches,
    /// Steps of everyone near a sculk sensor
    pub strides: FxHashMap<i32, Stride>,
}

pub struct Parts {
    pub data: &'static GameData,
    pub dir: PathBuf,
    pub config: Arc<Config>,
    pub access: Arc<RwLock<Access>>,
    pub net: Arc<Shared>,
    pub storage: Arc<Storage>,
    pub events: Receiver<Event>,
    pub world: World,
    /// Worlds of the other dimensions
    pub others: Vec<World>,
    pub level: Level,
    pub plugins: Plugins,
}

impl Server {
    pub fn new(parts: Parts) -> Result<Self, String> {
        let threshold = parts.config.compression_threshold;
        let saves = Saves {
            storage: parts.storage.clone(),
            pending: Mutex::default(),
            shards: std::array::from_fn(|_| Mutex::new(())),
        };
        let saga = Saga::restore(&parts.level.saga);
        let lair = Lair::restore(&parts.level.lair);
        let board = Board::load(&parts.level.board);
        let stash = Stash::new(parts.storage.load_stash().map_err(|e| format!("Command storage: {e}"))?);
        let watches = Watches::load(&parts.storage.load_watches().map_err(|e| format!("Stopwatches: {e}"))?);
        let bars = Bars::load(&parts.storage.load_bars().map_err(|e| format!("Bars: {e}"))?);
        let mut server = Self {
            bars,
            ids: Ids::new(parts.data)?,
            tables: Tables::new(parts.data),
            recipes: Recipes::new(parts.data),
            stings: Vec::new(),
            maps: Maps::new(parts.data, parts.storage.clone()),
            data: parts.data,
            config: parts.config,
            access: parts.access,
            net: parts.net,
            storage: parts.storage,
            events: parts.events,
            world: parts.world,
            parked: parts.others.into_iter().map(|world| Realm::new(world, threshold)).collect(),
            players: Players::default(),
            entities: Entities::default(),
            habitats: Habitat::load(parts.data),
            lairs: Lairs::load(parts.data),
            census: Census::default(),
            routes: 0,
            saga,
            lair,
            tracker: Tracker::new(threshold),
            moves: Vec::new(),
            level: parts.level,
            rng: Rng::new(rand::random()),
            plugins: parts.plugins,
            stats: Stats::new(),
            furnaces: FxHashSet::default(),
            stands: FxHashSet::default(),
            beacons: FxHashSet::default(),
            spawners: FxHashMap::default(),
            stop: None,
            dir: parts.dir,
            reload_plugins: false,
            plugins_busy: false,
            joining: VecDeque::new(),
            recent: FxHashMap::default(),
            hungry: Vec::new(),
            callers: Vec::new(),
            board,
            outcome: 0,
            flow: Flow::new(),
            packs: Packs::default(),
            stash,
            watches,
            strides: FxHashMap::default(),
            saves: Arc::new(saves),
            simulated: Vec::new(),
            next_entity: 0,
            tree: Vec::new(),
        };
        server.load_packs();
        let age = server.level.age.unsigned_abs();
        server.everywhere(|server| {
            server.world.tick = age;
            let known = server.level.portals.long_array(server.world.dim.name()).unwrap_or_default();
            server.world.portals = known.iter().map(|pos| BlockPos::unpack(*pos)).collect();
        });
        server.tree = (0..=4).map(|level| server.command_tree(level)).collect();
        // The surroundings of the spawn point stay loaded permanently.
        let radius = server.config.settings.performance.pregenerate_spawn_radius;
        let center = ChunkPos::of(server.level.spawn);
        square(center, radius.clamp(0, 32)).for_each(|pos| server.world.retain(pos));
        Ok(server)
    }

    /// Chunks in which something is currently happening.
    pub fn simulated(&mut self) -> &mut Vec<ChunkPos> {
        &mut self.simulated
    }

    pub fn next_entity_id(&mut self) -> i32 {
        self.next_entity = self.next_entity.wrapping_add(1).max(1);
        self.next_entity
    }

    /// Prepares the surroundings of the spawn point before players arrive.
    pub fn prepare(&mut self) {
        let radius = self.config.settings.performance.pregenerate_spawn_radius.clamp(0, 32);
        let center = ChunkPos::of(self.level.spawn);
        let mut open: Vec<ChunkPos> = square(center, radius).collect();
        let (total, start) = (open.len(), Instant::now());
        while !open.is_empty() && self.stop.is_none() {
            open.retain(|pos| !self.world.request(*pos));
            if let Ok(event) = self.events.recv_timeout(Duration::from_millis(20)) {
                self.handle(event);
                while let Ok(event) = self.events.try_recv() {
                    self.handle(event);
                }
            }
        }
        self.settle_chunks();
        info!("Spawn area ready: {total} chunks in {:.2} s", start.elapsed().as_secs_f64());
    }

    pub fn run(&mut self) {
        let mut next = Instant::now();
        (self.stats.mark, self.stats.count) = (next, 0);
        // A dedicated thread wakes up with millisecond accuracy. Waiting on the event channel alone
        // would only be accurate to about 15 ms on Windows.
        let (wake, woken) = bounded::<()>(1);
        let running = Arc::new(AtomicBool::new(true));
        let ticker = std::thread::spawn({
            let running = running.clone();
            let mut at = next;
            move || {
                while running.load(Ordering::Relaxed) {
                    at += TICK;
                    std::thread::sleep(at.saturating_duration_since(Instant::now()));
                    let _ = wake.try_send(());
                }
            }
        });
        let events = self.events.clone();
        let mut between = Duration::ZERO;
        while self.stop.is_none() {
            let start = Instant::now();
            if start.saturating_duration_since(next) > Duration::from_secs(3) {
                let behind = start.duration_since(next).as_millis() / 50;
                warning!("The server cannot keep up and skips {behind} ticks");
                next = start;
            }
            self.tick();
            self.stats.record(start.elapsed() + between);
            between = Duration::ZERO;
            next += TICK;
            while self.stop.is_none() && Instant::now() < next {
                select! {
                    recv(events) -> event => if let Ok(event) = event {
                        let start = Instant::now();
                        self.handle(event);
                        between += start.elapsed();
                    },
                    recv(woken) -> _ => {}
                }
            }
        }
        running.store(false, Ordering::Relaxed);
        let _ = ticker.join();
        self.shutdown();
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Join(join) => self.joining.push_back(join),
            Event::World(dim, done) => self.visit(dim, |server| server.world.finish(done)),
            Event::Console(line) => _ = self.execute(&mut Source::Console, &line),
            Event::Remote { command, reply } => _ = self.execute(&mut Source::Remote(reply), &command),
            Event::Task(task) => task(self),
            Event::Stop => self.stop = Some("Stopping the server".into()),
        }
    }

    pub fn tick(&mut self) {
        let start = Instant::now();
        while let Ok(event) = self.events.try_recv() {
            self.handle(event);
            // Under overload, do not spend the whole tick on results.
            if start.elapsed() > TICK / 4 {
                break;
            }
        }
        self.everywhere(|server| server.world.tick += 1);
        let tick = self.world.tick;
        let mut mark = start;
        for _ in 0..JOINS_PER_TICK {
            let Some(join) = self.joining.pop_front() else { break };
            self.join(*join);
        }
        self.everywhere(Self::settle_chunks);
        self.stats.lap(0, &mut mark);
        if std::mem::take(&mut self.reload_plugins) {
            self.reload_scripts();
        }
        self.with_plugins(|plugin, server| plugin.on_tick(server));
        self.stats.lap(1, &mut mark);

        self.process_input();
        self.stats.lap(2, &mut mark);
        for pid in self.players.ids() {
            self.beside(pid, |server| server.tick_player(pid));
        }
        self.stats.lap(3, &mut mark);
        self.everywhere(Self::tick_world);
        self.stats.lap(4, &mut mark);
        self.everywhere(|server| {
            server.populate();
            if server.world.dim == Dim::Overworld {
                server.tick_saga();
            }
            if server.world.dim == Dim::End {
                server.tick_lair();
            }
            server.routes = MAX_ROUTES;
            server.tick_entities();
            server.settle_stings();
            server.tick_machines();
        });
        self.follow_players();
        self.tick_statistics();
        self.tick_time();
        self.stats.lap(5, &mut mark);

        self.everywhere(|server| {
            server.publish_blocks();
            server.relay_players();
            server.tracker.flush(&mut server.players);
        });
        self.stats.lap(6, &mut mark);
        self.everywhere(|server| {
            server.update_sight();
            server.stream_chunks();
        });
        self.stats.lap(7, &mut mark);
        self.publish_board();
        self.everywhere(Self::sync_windows);
        if tick.is_multiple_of(20) {
            self.every_second();
        }
        for (_, player) in self.players.iter_mut() {
            if let Some(sequence) = player.ack.take() {
                player.out.send(packets::block_ack(sequence));
            }
            player.link.flush(&mut player.out);
        }
        self.stats.lap(8, &mut mark);
    }

    /// Carries out the collected consequences of block changes.
    fn apply_effects(&mut self) {
        for effect in std::mem::take(&mut self.world.effects) {
            match effect {
                Effect::Drop(pos, stack) => self.drop_at(pos, stack),
                Effect::Broken(pos, state) => {
                    self.tracker.emit(ChunkPos::of(pos), &packets::level_event(2001, pos, i32::from(state)));
                }
                Effect::Fall(pos, state) => {
                    let at = [f64::from(pos.x) + 0.5, f64::from(pos.y), f64::from(pos.z) + 0.5];
                    self.spawn(Kind::Falling { state, start: pos }, at, [0.0; 3]);
                }
                Effect::Sound(pos, name, volume, pitch) => {
                    let at = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
                    self.sound(name, packets::sound::BLOCKS, at, volume, pitch);
                }
                Effect::Event(pos, action, param, block) => {
                    self.tracker.emit(ChunkPos::of(pos), &packets::block_event(pos, action, param, block));
                }
                Effect::Level(kind, pos, value) => {
                    self.tracker.emit(ChunkPos::of(pos), &packets::level_event(kind, pos, value));
                }
                Effect::Swing(pos, state) => {
                    let at = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
                    let pitch = 0.9 + self.rng.f32() * 0.1;
                    self.sound(&self.swing_sound(state), packets::sound::BLOCKS, at, 1.0, pitch);
                    let open = self.world.flag(state, "open");
                    self.world.vibrate(at, if open { frequency::OPEN } else { frequency::CLOSE }, false);
                }
                Effect::Act(pos, act) => self.act(pos, act),
                Effect::Swarm(pos, state, bees) => self.swarm(pos, state, &bees),
                Effect::Ripple(from, pos, ticks) => {
                    if let Some(kind) = self.data.registry_id("minecraft:particle_type", "minecraft:vibration") {
                        self.tracker.emit(ChunkPos::of(pos), &packets::ripple(kind, from, pos, ticks));
                    }
                }
            }
        }
    }

    /// Everything that works after the entities had their turn: moving blocks, hoppers, sensors.
    fn tick_machines(&mut self) {
        self.apply_effects();
        self.tread();
        self.tick_pistons();
        self.world.calm(&self.tables, &mut self.rng);
        self.tick_hoppers();
        self.tick_crafters();
        self.tick_jukeboxes();
        self.tick_daylight();
        self.tick_sensors();
        self.tick_order_carts();
        // One round of consequences: a dispenser may set off something new.
        for _ in 0..4 {
            self.world.calm(&self.tables, &mut self.rng);
            if self.world.effects.is_empty() {
                break;
            }
            self.apply_effects();
        }
    }

    /// Puts newly loaded chunks into operation and cleans up after unloaded ones.
    fn settle_chunks(&mut self) {
        for pos in std::mem::take(&mut self.world.arrived) {
            self.restore_entities(pos);
            if self.world.newborn.remove(&pos) {
                self.first_herds(pos);
            }
            self.world.resume_ticks(pos);
            self.world.wake_columns(&self.tables, pos);
            self.world.unpack(pos);
            self.world.note_portals(pos);
            self.world.note_rifts(pos);
            let Some(live) = self.world.live(pos) else { continue };
            let furnaces = live.chunk.block_entities.iter().filter(|(_, e)| match e {
                BlockEntity::Furnace(f) => f.burn_left > 0 || !f.items[0].is_empty(),
                _ => false,
            });
            let furnaces: Vec<BlockPos> = furnaces.map(|(key, _)| live.chunk.entity_pos(*key)).collect();
            self.furnaces.extend(furnaces);
            let states = live.chunk.block_entities.keys().map(|key| live.chunk.entity_pos(*key));
            let works: Vec<(BlockPos, u16)> = states.map(|at| (at, self.world.block(at))).collect();
            for (key, entity) in &live.chunk.block_entities {
                match entity {
                    BlockEntity::Brewing(_) => _ = self.stands.insert(live.chunk.entity_pos(*key)),
                    BlockEntity::Other(tag) if tag.string("primary_effect").is_some() => {
                        self.beacons.insert(live.chunk.entity_pos(*key));
                    }
                    BlockEntity::Other(tag) if self.is_spawner(live.chunk.entity_pos(*key)) => {
                        self.spawners.insert(live.chunk.entity_pos(*key), crate::spawners::delay_of(tag));
                    }
                    _ => {}
                }
            }
            for (at, state) in works {
                self.world.enlist(at, state);
            }
            self.world.resume_moving(pos);
        }
        for pos in std::mem::take(&mut self.world.gone) {
            if !self.world.is_loaded(pos) {
                self.forget_entities(pos);
                self.world.rifts.retain(|at, _| ChunkPos::of(*at) != pos);
            }
        }
    }

    fn tick_world(&mut self) {
        let tick = self.world.tick;
        self.world.embers.reach = self.level.rules.fire_spread_radius_around_player;
        self.world.embers.difficulty = self.level.difficulty;
        self.world.embers.players.clear();
        self.world.embers.players.extend(self.players.locals().map(|(_, player)| block_at(player.pos)));
        self.world.calm(&self.tables, &mut self.rng);
        self.apply_effects();
        self.world.begin_ticks();
        self.world.handling = true;
        let mut left = MAX_UPDATES;
        self.world.digest(&self.tables, &mut self.rng, &mut left);
        // Whatever acts outside the blocks does so before the next block has its turn.
        while self.world.run_ticks(&self.tables, &mut self.rng, &mut left) {
            self.apply_effects();
            self.world.digest(&self.tables, &mut self.rng, &mut left);
        }
        self.world.handling = false;
        if tick.is_multiple_of(20) || self.simulated.is_empty() {
            self.world.simulated(&mut self.simulated);
        }
        // A quarter of the chunks per tick with four times the number of attempts: the same growth
        // rate with far fewer memory accesses.
        let quarter = (tick % 4) as usize;
        let chunks: Vec<ChunkPos> = self.simulated.iter().skip(quarter).step_by(4).copied().collect();
        let picks = self.level.rules.random_tick_speed.min(4096) * 4;
        if picks > 0 {
            self.world.random_ticks(&self.tables, &chunks, picks, &mut self.rng);
        }
        self.world.calm(&self.tables, &mut self.rng);
        let (tables, rng) = (&self.tables, &mut self.rng);
        self.world.run_block_events(|world| world.digest(tables, rng, &mut left));
        self.apply_effects();
        self.tick_furnaces();
        self.tick_hearths();
        self.tick_hives();
        self.tick_stands();
        self.tick_beacons();
        self.tick_spawners();
        self.tick_rifts();
        if self.world.dim.has_weather() {
            self.tick_storm();
        }
    }

    fn tick_time(&mut self) {
        let was_raining = self.level.rain > 0.2;
        if self.level.advance(&mut self.rng) {
            let raining = self.level.rain > 0.2;
            if raining != was_raining {
                self.spread(&packets::game_event(if raining { game::RAIN_START } else { game::RAIN_STOP }, 0.0));
            }
            self.spread(&packets::game_event(game::RAIN_LEVEL, self.level.rain));
            self.spread(&packets::game_event(game::THUNDER_LEVEL, self.level.thunder));
        }
        self.world.raining = self.level.rain > 0.2;
        self.tick_sleep();
        if self.world.tick.is_multiple_of(20) {
            self.broadcast(&self.time_packet());
        }
    }

    pub fn time_packet(&self) -> Buf {
        let rate = if self.level.rules.advance_time { 1.0 } else { 0.0 };
        packets::time(self.level.age, self.ids.clock, self.level.clock, rate)
    }

    /// Sends block changes to everyone who has the chunk.
    fn publish_blocks(&mut self) {
        let threshold = self.config.compression_threshold;
        for (pos, updates) in self.world.collect_changes() {
            let mut frames = BytesMut::new();
            updates.iter().for_each(|update| link::frame(threshold, update, &mut frames));
            let frames = frames.freeze();
            let Some(live) = self.world.live(pos) else { continue };
            for pid in &live.viewers {
                if let Some(player) = self.players.get_mut(*pid) {
                    player.out.shared(frames.clone());
                }
            }
        }
    }

    /// Reports movement and appearance of all players to their viewers.
    fn relay_players(&mut self) {
        let tick = self.world.tick;
        for pid in self.players.local_ids() {
            let player = &mut self.players[pid];
            let Some(cell) = player.cell else { continue };
            let mut next = Relay::new(player.pos, player.yaw, player.pitch, player.ground);
            let last = player.relay;
            if player.vehicle.is_some() {
                // Clients seat passengers themselves.
                next.pos = last.pos;
            }
            let changed_look = (player.visible_flags(), player.pose) != (player.flags, player.shown_pose);
            let worn: [ItemStack; 6] = std::array::from_fn(|i| {
                let item = player.equipment()[i];
                if *item == player.worn[i] { ItemStack::EMPTY } else { item.clone() }
            });
            let changed_worn: Vec<u8> =
                (0u8..6).filter(|i| player.worn[usize::from(*i)] != *player.equipment()[usize::from(*i)]).collect();
            if changed_look {
                (player.flags, player.shown_pose) = (player.visible_flags(), player.pose);
            }
            for i in &changed_worn {
                player.worn[usize::from(*i)] = worn[usize::from(*i)].clone();
            }
            let alone = self.tracker.watchers(cell).len() <= 1;
            // Every second tick is enough, the client glides between the points.
            let due = (tick + pid as u64).is_multiple_of(2);
            if alone {
                player.relay = next;
                if !changed_worn.is_empty() {
                    self.update_attributes(pid);
                }
                continue;
            }
            let entity = player.entity;
            let metadata = changed_look.then(|| player.metadata());
            if due && next != last {
                player.relay = next;
            }
            if let Some(metadata) = metadata {
                self.tracker.emit_from(&mut self.players, pid, &metadata);
            }
            if !changed_worn.is_empty() {
                let items: Vec<(u8, &ItemStack)> = changed_worn.iter().map(|i| (*i, &worn[usize::from(*i)])).collect();
                let equipment = packets::equipment(entity, &items);
                self.tracker.emit_from(&mut self.players, pid, &equipment);
                self.update_attributes(pid);
            }
            if !due || next == last {
                continue;
            }
            let player = &self.players[pid];
            for packet in self.move_packets(entity, &last, &next, player.yaw, player.pitch) {
                self.tracker.emit_from(&mut self.players, pid, &packet);
            }
        }
    }

    /// Packets that describe a movement from `last` to `next`.
    pub fn move_packets(&self, entity: i32, last: &Relay, next: &Relay, yaw: f32, pitch: f32) -> Vec<Buf> {
        let ids = &self.data.packets.play_out;
        let delta: [i64; 3] = std::array::from_fn(|i| next.pos[i] - last.pos[i]);
        let turned = (next.yaw, next.pitch) != (last.yaw, last.pitch);
        let mut out = Vec::with_capacity(2);
        if delta.iter().any(|d| d.abs() > 32_000) {
            // Too far for a difference: complete position
            out.push(self.sync_packet(entity, next.position(), yaw, pitch, next.ground));
        } else if delta != [0; 3] {
            let mut packet = Buf::new();
            packet.varint(if turned { ids.move_entity_pos_rot } else { ids.move_entity_pos });
            packet.varint(entity);
            packet.varint(i32::from(next.ground));
            delta.iter().for_each(|d| packet.extend_from_slice(&(*d as i16).to_be_bytes()));
            if turned {
                packet.extend_from_slice(&[next.yaw, next.pitch]);
            }
            out.push(packet);
        } else if turned || next.ground != last.ground {
            let mut packet = Buf::new();
            packet.varint(ids.move_entity_rot);
            packet.varint(entity);
            packet.extend_from_slice(&[u8::from(next.ground), next.yaw, next.pitch]);
            out.push(packet);
        }
        if next.head != last.head {
            let mut packet = Buf::new();
            packet.varint(ids.rotate_head);
            packet.varint(entity);
            packet.push(next.head);
            out.push(packet);
        }
        out
    }

    pub fn sync_packet(&self, entity: i32, pos: [f64; 3], yaw: f32, pitch: f32, ground: bool) -> Buf {
        let mut out = Vec::with_capacity(48);
        out.varint(self.data.packets.play_out.entity_position_sync);
        out.varint(entity);
        out.varint(0);
        pos.iter().for_each(|v| out.extend_from_slice(&v.to_be_bytes()));
        out.extend_from_slice(&yaw.to_be_bytes());
        out.extend_from_slice(&pitch.to_be_bytes());
        out.push(u8::from(ground));
        out
    }

    fn frames(&self, body: Body) -> bytes::Bytes {
        let mut out = BytesMut::new();
        for packet in self.appearance(body) {
            link::frame(self.config.compression_threshold, &packet, &mut out);
        }
        out.freeze()
    }

    /// After all movements, sorts out who sees whom.
    fn update_sight(&mut self) {
        // First the visible ones move, then the viewers. Before the second step every client
        // therefore knows exactly the members of its old surroundings.
        for step in std::mem::take(&mut self.moves) {
            let exists = match step.body {
                Body::Entity(index) => self.entities.get(index).is_some_and(|e| e.id == step.id),
                Body::Player(pid) => self.players.get(pid).is_some_and(|p| p.entity == step.id),
            };
            self.transfer(step.body, step.id, Some(step.from), exists.then_some(step.to));
        }
        let ids = self.players.local_ids();
        for pid in &ids {
            let player = &mut self.players[*pid];
            let hidden = player.mode == GameMode::Spectator
                || player.credits
                || player.dead.is_some_and(|at| self.world.tick > at + 20);
            let next = (!hidden).then(|| player.chunk());
            let (old, entity) = (player.cell, player.entity);
            if next == old {
                continue;
            }
            player.cell = next;
            if old.is_none() {
                player.relay = Relay::new(player.pos, player.yaw, player.pitch, player.ground);
                (player.flags, player.shown_pose) = (player.visible_flags(), player.pose);
                player.worn = player.equipment().map(Clone::clone);
            }
            let body = Body::Player(*pid);
            if let Some(old) = old {
                self.tracker.remove(old, body);
            }
            if let Some(next) = next {
                self.tracker.add(next, body);
            }
            self.transfer(body, entity, old, next);
        }
        let (view, sim) = (self.config.view_distance, self.config.simulation_distance);
        let track = self.config.settings.performance.entity_tracking_chunks;
        for pid in ids {
            let player = &mut self.players[pid];
            let center = player.chunk();
            let radius = view.min(player.settings.view_distance.clamp(2, 32));
            if player.credits || (player.view.center, player.view.radius) == (center, radius) {
                continue;
            }
            let (old, reach) = (player.view.center, player.view.watching);
            let watching = track.clamp(1, 32).min(radius);
            player.view.recenter(pid, &mut self.world, center, radius, sim.min(radius), &mut player.out);
            player.view.watching = watching;
            let mut lost = Vec::new();
            for pos in square(old, reach).filter(|pos| pos.distance(center) > watching) {
                self.tracker.unwatch(pos, pid);
                lost.extend(
                    self.tracker.members(pos).filter(|b| *b != Body::Player(pid)).filter_map(|b| self.network_id(b)),
                );
            }
            if !lost.is_empty() {
                self.players[pid].out.send(packets::remove_entities(&lost));
            }
            for pos in square(center, watching).filter(|pos| reach < 0 || pos.distance(old) > reach) {
                self.tracker.watch(pos, pid);
                let members: Vec<Body> = self.tracker.members(pos).filter(|b| *b != Body::Player(pid)).collect();
                for body in members {
                    let frames = self.frames(body);
                    self.players[pid].out.shared(frames);
                }
            }
        }
    }

    fn network_id(&self, body: Body) -> Option<i32> {
        match body {
            Body::Player(pid) => self.players.get(pid).map(|p| p.entity),
            Body::Entity(index) => self.entities.get(index).map(|e| e.id),
        }
    }

    /// Reports a move to everyone for whom something appears or disappears.
    pub fn transfer(&mut self, body: Body, id: i32, from: Option<ChunkPos>, to: Option<ChunkPos>) {
        let seen = |tracker: &Tracker, pos: Option<ChunkPos>| -> Vec<Pid> {
            pos.map_or_else(Vec::new, |pos| tracker.watchers(pos).to_vec())
        };
        let (before, after) = (seen(&self.tracker, from), seen(&self.tracker, to));
        let known: FxHashSet<Pid> = before.iter().copied().collect();
        let still: FxHashSet<Pid> = after.iter().copied().collect();
        let me = match body {
            Body::Player(pid) => Some(pid),
            Body::Entity(_) => None,
        };
        let gone = link::shared(self.config.compression_threshold, &packets::remove_entities(&[id]));
        for pid in before.iter().filter(|p| !still.contains(p) && Some(**p) != me) {
            if let Some(player) = self.players.get_mut(*pid) {
                player.out.shared(gone.clone());
            }
        }
        if after.iter().any(|p| !known.contains(p) && Some(*p) != me) {
            let frames = self.frames(body);
            for pid in after.iter().filter(|p| !known.contains(p) && Some(**p) != me) {
                if let Some(player) = self.players.get_mut(*pid) {
                    player.out.shared(frames.clone());
                }
            }
        }
    }

    pub fn moved(&mut self, body: Body, id: i32, from: ChunkPos, to: ChunkPos) {
        self.moves.push(Move { body, id, from, to });
    }

    fn stream_chunks(&mut self) {
        // Start in rotation, so that in a crowd it is not always the same ones who go first.
        let ids = self.players.local_ids();
        let start = if ids.is_empty() { 0 } else { self.world.tick as usize % ids.len() };
        for pid in ids[start..].iter().chain(&ids[..start]) {
            let player = &mut self.players[*pid];
            player.view.stream(*pid, &mut self.world, &mut player.out);
        }
    }

    fn every_second(&mut self) {
        let tick = self.world.tick;
        let performance = &self.config.settings.performance;
        let (autosave, unload) =
            (performance.autosave_seconds.max(10) * 20, performance.unload_after_seconds.max(1) * 20);
        self.tend_maps();
        self.everywhere(|server| {
            let (tracker, entities) = (&server.tracker, &server.entities);
            server.world.maintain(autosave, unload, &|pos| crate::entity::loose(tracker, entities, pos));
        });
        let due: Vec<Pid> =
            self.players.iter().filter(|(_, p)| tick - p.saved_at >= autosave).map(|(pid, _)| pid).collect();
        due.into_iter().for_each(|pid| _ = self.save_player(pid));
        if tick % autosave < 20 {
            self.save_level();
        }
        self.recent.retain(|_, (at, _)| tick - *at < 2400);
        self.keep_connections();
        self.update_tab();
        self.update_boss_bar();
        self.update_status();
    }

    fn update_status(&self) {
        let mut status = self.net.status.lock();
        status.online = self.players.len();
        status.sample = if self.config.hide_players {
            Vec::new()
        } else {
            let listed = self.players.iter().filter(|(_, p)| p.settings.allow_listing);
            listed.take(12).map(|(_, p)| (p.name().to_owned(), p.profile.id)).collect()
        };
    }

    fn keep_connections(&mut self) {
        let (now, tick) = (Instant::now(), self.world.tick);
        let idle = u64::from(self.config.idle_minutes) * 1200;
        let mut out = Vec::new();
        for (pid, player) in self.players.iter_mut() {
            match player.keep_alive {
                Some((_, sent)) if now.duration_since(sent) > TIMEOUT => out.push((pid, "Timed out")),
                None if now.duration_since(player.last_keep_alive) > KEEP_ALIVE => {
                    let id = rand::random::<i64>();
                    player.keep_alive = Some((id, now));
                    player.last_keep_alive = now;
                    player.out.send(packets::keep_alive(id));
                }
                _ => {}
            }
            if idle > 0 && tick - player.active > idle && player.level == 0 {
                out.push((pid, "You were idle for too long"));
            }
        }
        for (pid, reason) in out {
            self.kick(pid, &Text::new(reason));
        }
        // Refresh the connection quality in the player list every 30 seconds.
        if tick % 600 == 0 && !self.players.is_empty() {
            let mut packet = packets::info_update(0x10, self.players.len());
            for (_, player) in self.players.iter() {
                packet.uuid(player.profile.id);
                packet.varint(player.ping);
            }
            self.broadcast(&packet);
        }
    }

    /// Inserts the server's measurements into a text from the settings.
    fn fill_figures(&self, text: &str) -> String {
        let memory = memory_stats::memory_stats().map_or(0, |stats| stats.physical_mem);
        text.replace("{online}", &self.players.len().to_string())
            .replace("{max}", &self.config.max_players.to_string())
            .replace("{tps}", &format!("{:.1}", self.stats.tps(5)))
            .replace("{mspt}", &format!("{:.1}", self.stats.mspt(100).0))
            .replace("{ram}", &(memory >> 20).to_string())
    }

    /// Bar with the server values. Fill and color follow the tick rate.
    fn update_boss_bar(&mut self) {
        if self.players.is_empty() {
            return;
        }
        let text = &self.config.settings.chat.boss_bar;
        if text.is_empty() {
            // Someone can still see a bar only after a `/reload`.
            for (_, player) in self.players.iter_mut().filter(|(_, p)| p.boss_bar) {
                player.boss_bar = false;
                player.out.send(packets::boss_bar_hide(BOSS_BAR));
            }
            return;
        }
        let title = Text::legacy(&self.fill_figures(text));
        let tps = self.stats.tps(5);
        let color = match tps {
            19.0.. => packets::boss_bar::GREEN,
            15.0.. => packets::boss_bar::YELLOW,
            _ => packets::boss_bar::RED,
        };
        let progress = (tps / 20.0) as f32;
        let threshold = self.config.compression_threshold;
        let show = link::shared(threshold, &packets::boss_bar_show(BOSS_BAR, &title, progress, color, false));
        let mut update = BytesMut::new();
        let parts = packets::boss_bar_update(BOSS_BAR, &title, progress, color);
        parts.iter().for_each(|part| link::frame(threshold, part, &mut update));
        let update = update.freeze();
        for (_, player) in self.players.iter_mut() {
            let known = std::mem::replace(&mut player.boss_bar, true);
            player.out.shared(if known { update.clone() } else { show.clone() });
        }
    }

    fn update_tab(&mut self) {
        let chat = &self.config.settings.chat;
        if chat.tab_header.is_empty() && chat.tab_footer.is_empty() {
            return;
        }
        let personal = chat.tab_header.contains("{ping}") || chat.tab_footer.contains("{ping}");
        let (header, footer) = (self.fill_figures(&chat.tab_header), self.fill_figures(&chat.tab_footer));
        let fill = |text: &str, ping: i32| Text::legacy(&text.replace("{ping}", &ping.to_string()));
        let threshold = self.config.compression_threshold;
        let build = |ping: i32| link::shared(threshold, &packets::tab_list(&fill(&header, ping), &fill(&footer, ping)));
        if personal {
            // Equal pings result in the same packet.
            let mut cache: FxHashMap<i32, bytes::Bytes> = FxHashMap::default();
            let pings: Vec<(Pid, i32)> = self.players.iter().map(|(pid, p)| (pid, p.ping)).collect();
            let frames: Vec<_> = pings
                .into_iter()
                .map(|(pid, ping)| (pid, cache.entry(ping).or_insert_with(|| build(ping)).clone()))
                .collect();
            for (pid, frame) in frames {
                self.players[pid].out.shared(frame);
            }
        } else {
            let frame = build(0);
            for (_, player) in self.players.iter_mut() {
                player.out.shared(frame.clone());
            }
        }
    }

    // ---- Messages -----------------------------------------------------------------

    /// Sends a packet to all players.
    pub fn broadcast(&mut self, payload: &[u8]) {
        let frame = link::shared(self.config.compression_threshold, payload);
        for (_, player) in self.players.iter_mut() {
            player.out.shared(frame.clone());
        }
    }

    /// Only for those in the current dimension
    pub fn spread(&mut self, payload: &[u8]) {
        let frame = link::shared(self.config.compression_threshold, payload);
        for (_, player) in self.players.locals_mut() {
            player.out.shared(frame.clone());
        }
    }

    /// Message to everyone and to the log.
    pub fn announce(&mut self, text: &Text) {
        info!("{}", text.ansi());
        self.broadcast(&packets::system_chat(text, false));
    }

    pub fn sound(&mut self, name: &str, category: i32, pos: [f64; 3], volume: f32, pitch: f32) {
        if let Some(id) = self.sound_id(name) {
            let packet = packets::sound(id, category, pos, volume, pitch, self.rng.next_u64() as i64);
            self.tracker.emit(ChunkPos::at(pos[0], pos[2]), &packet);
        }
    }

    pub fn sound_id(&self, name: &str) -> Option<i32> {
        let id = self.data.registry_id("minecraft:sound_event", &format!("minecraft:{name}"));
        debug_assert!(id.is_some(), "unknown sound {name}");
        id
    }

    /// Sound of a block for everyone nearby.
    pub fn block_sound(&mut self, pos: BlockPos, id: i32, volume: f32, pitch: f32) {
        let at = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
        let seed = self.rng.next_u64() as i64;
        let packet = packets::sound(id, packets::sound::BLOCKS, at, (volume + 1.0) / 2.0, pitch * 0.8, seed);
        self.tracker.emit(ChunkPos::of(pos), &packet);
    }

    // ---- Coming and going -----------------------------------------------------------

    fn join(&mut self, join: Join) {
        if join.link.is_closed() {
            return;
        }
        let id = join.profile.id;
        let same = |p: &Player| p.profile.id == id || p.name().eq_ignore_ascii_case(&join.profile.name);
        let double: Vec<Pid> = self.players.iter().filter(|(_, p)| same(p)).map(|(pid, _)| pid).collect();
        for old in double {
            self.kick(old, &Text::new("You logged in from another location"));
        }
        let level = self.access.read().level(id);
        // What has only just been saved is newer than the data from the disk.
        let saved = self.recent.remove(&id).map(|(_, state)| state).or_else(|| join.saved.clone());
        let entity = self.next_entity_id();
        let mut player = Player::new(entity, &join, level, self.config.compression_threshold, self.world.tick);
        let mut placed = saved.as_ref().is_some_and(|tag| player.load_nbt(self.data, tag));
        if !self.has_dim(player.dim) {
            (player.dim, placed) = (Dim::Overworld, false);
        }
        if saved.is_none() || self.config.force_game_mode {
            player.mode = GameMode::parse(&self.config.game_mode).unwrap_or(GameMode::Survival);
        }
        if player.health <= 0.0 {
            // Whoever left dead starts at the spawn point.
            (player.health, player.food, player.saturation, player.fire) = (20.0, 20, 5.0, 0);
        } else if placed {
            player.ground = true;
        }
        if !placed || saved.as_ref().and_then(|t| t.double("Health")).is_some_and(|h| h <= 0.0) {
            player.dim = Dim::Overworld;
            player.pos = self.spawn_position(player.respawn.filter(|_| player.respawn_dim == Dim::Overworld));
            player.yaw = self.level.spawn_yaw;
        }
        player.flying &= player.mode.may_fly();
        let ip = if self.config.log_ips { player.link.addr.to_string() } else { "<IP hidden>".into() };
        let at = player.block();
        let pid = self.players.insert(player);
        self.beside(pid, |server| server.welcome(pid));
        info!("{}[{ip}] joined ({at}, entity {entity})", join.profile.name);
        let message = self.config.settings.chat.join_message.replace("{name}", &join.profile.name);
        if !message.is_empty() {
            self.broadcast(&packets::system_chat(&Text::legacy(&message), false));
        }
        self.beside(pid, |server| server.with_plugins(|plugin, server| plugin.on_join(server, pid)));
    }

    /// All packets a client needs to enter the game.
    fn welcome(&mut self, pid: Pid) {
        let radius = self.config.view_distance;
        let mut login = Vec::with_capacity(128);
        login.varint(self.data.packets.play_out.login);
        login.extend_from_slice(&self.players[pid].entity.to_be_bytes());
        login.boolean(self.level.hardcore);
        let dims = self.dims();
        login.varint(dims.len() as i32);
        dims.iter().for_each(|dim| login.string(dim.name()));
        login.varint(self.config.max_players as i32);
        login.varint(radius);
        login.varint(self.config.simulation_distance);
        login.boolean(false);
        login.boolean(!self.level.rules.immediate_respawn);
        login.boolean(false);
        self.write_spawn_info(pid, &mut login);
        login.boolean(self.config.online_mode);
        login.boolean(false);

        let tree = self.tree[usize::from(self.players[pid].level.min(4))].clone();
        let time = self.time_packet();
        let (spawn, yaw) = (self.level.spawn, self.level.spawn_yaw);
        let (difficulty, rain, thunder) = (self.level.difficulty, self.level.rain, self.level.thunder);
        let instant = self.level.rules.immediate_respawn;
        let player = &mut self.players[pid];
        let out = &mut player.out;
        out.send(login);
        out.send(packets::difficulty(difficulty));
        out.send(packets::recipes(self.data));
        out.send(tree);
        let abilities = player.abilities();
        let out = &mut player.out;
        out.send(abilities);
        out.send(packets::held_slot(player.held));
        // Levels 0 to 4 unlock the game mode switcher in the client, for example.
        out.send(packets::entity_event(player.entity, 24 + player.level.min(4)));
        out.send(packets::spawn_point(OVERWORLD, spawn, yaw));
        out.send(time);
        if rain > 0.0 && self.world.dim.has_weather() {
            out.send(packets::game_event(game::RAIN_START, 0.0));
            out.send(packets::game_event(game::RAIN_LEVEL, rain));
            out.send(packets::game_event(game::THUNDER_LEVEL, thunder));
        }
        if instant {
            out.send(packets::game_event(game::INSTANT_RESPAWN, 1.0));
        }
        self.introduce(pid);
        self.send_board(pid);
        self.send_bars(pid);
        let player = &mut self.players[pid];
        let (pos, yaw, pitch) = (player.pos, player.yaw, player.pitch);
        player.out.send(packets::game_event(game::AWAIT_CHUNKS, 0.0));
        self.teleport(pid, pos, yaw, pitch);
        self.refresh_player(pid);
    }

    fn write_spawn_info(&self, pid: Pid, out: &mut Buf) {
        let player = &self.players[pid];
        out.varint(self.ids.dimensions[player.dim as usize]);
        out.string(player.dim.name());
        out.extend_from_slice(&hashed_seed(self.level.seed).to_be_bytes());
        out.varint(player.mode as i32);
        out.varint(0);
        out.boolean(false);
        out.boolean(self.config.flat && player.dim == Dim::Overworld);
        out.boolean(false);
        out.varint(0);
        out.varint(player.dim.sea_level());
    }

    /// Resets the client after death or for another dimension. With `keep`, the player stays the same.
    pub fn send_respawn(&mut self, pid: Pid, keep: bool) {
        let mut packet = Vec::with_capacity(64);
        packet.varint(self.data.packets.play_out.respawn);
        self.write_spawn_info(pid, &mut packet);
        // Attributes and the visible state of the body
        packet.push(if keep { 3 } else { 0 });
        let player = &mut self.players[pid];
        player.out.send(packet);
        player.out.send(packets::game_event(game::AWAIT_CHUNKS, 0.0));
    }

    /// Introduces the new player to everyone and vice versa.
    fn introduce(&mut self, pid: Pid) {
        const FIELDS: u8 = 1 | 4 | 8 | 0x10 | 0x80;
        let entry = |player: &Player, out: &mut Buf| {
            out.uuid(player.profile.id);
            out.string(player.name());
            net::write_properties(&player.profile.properties, out);
            out.varint(player.mode as i32);
            out.boolean(true);
            out.varint(player.ping);
            out.boolean(player.settings.skin_parts & 0x40 != 0);
        };
        let mut everyone = packets::info_update(FIELDS, self.players.len());
        self.players.iter().for_each(|(_, p)| entry(p, &mut everyone));
        let mut newcomer = packets::info_update(FIELDS, 1);
        entry(&self.players[pid], &mut newcomer);
        let newcomer = link::shared(self.config.compression_threshold, &newcomer);
        for (other, player) in self.players.iter_mut() {
            if other == pid {
                player.out.send(everyone.clone());
            } else {
                player.out.shared(newcomer.clone());
            }
        }
    }

    /// Transmits inventory, values and attributes completely.
    pub fn refresh_player(&mut self, pid: Pid) {
        self.resend_window(pid);
        self.update_attributes(pid);
        self.resend_effects(pid);
        let player = &mut self.players[pid];
        player.shown_health = (-1.0, 0, 0.0);
        let experience = packets::experience(player.xp_progress, player.xp_level, player.xp_total);
        player.out.send(experience);
        let metadata = player.metadata();
        player.out.send(metadata);
    }

    /// Disconnects a player with a reason.
    pub fn kick(&mut self, pid: Pid, reason: &Text) {
        if let Some(player) = self.players.get_mut(pid) {
            player.out.send(packets::disconnect(reason));
            player.link.finish(&mut player.out);
            player.link.reason.lock().get_or_insert_with(|| reason.plain());
        }
        self.leave(pid);
    }

    /// Removes a player and saves their data.
    pub fn leave(&mut self, pid: Pid) {
        if self.players.get(pid).is_none() {
            return;
        }
        self.beside(pid, |server| server.leave_here(pid));
    }

    fn leave_here(&mut self, pid: Pid) {
        self.with_plugins(|plugin, server| plugin.on_quit(server, pid));
        if self.players.get(pid).is_none() {
            return;
        }
        self.count(pid, crate::stats::Criterion::Custom("leave_game"), 1);
        self.close_window(pid, false);
        self.wake(pid);
        self.unseat(pid);
        self.stop_digging(pid);
        let state = self.save_player(pid);
        let id = self.players[pid].profile.id;
        self.recent.insert(id, (self.world.tick, state));
        self.hide_player(pid);
        self.forget_viewer(pid);
        let Some(player) = self.players.remove(pid) else { return };
        let reason = player.link.reason.lock().clone().unwrap_or_else(|| "Connection closed".into());
        player.link.fail(&reason);
        info!("{} left: {}", player.name(), crate::log::clean(&reason));
        self.broadcast(&packets::info_remove(&[id]));
        let message = self.config.settings.chat.quit_message.replace("{name}", player.name());
        if !message.is_empty() && self.stop.is_none() {
            self.broadcast(&packets::system_chat(&Text::legacy(&message), false));
        }
    }

    pub fn release_view(&mut self, pid: Pid, mut view: View) {
        let player = &mut self.players[pid];
        square(view.center, view.watching).for_each(|pos| self.tracker.unwatch(pos, pid));
        let center = view.center;
        view.recenter(pid, &mut self.world, center, 0, 0, &mut player.out);
    }

    pub fn save_player(&mut self, pid: Pid) -> Compound {
        let tick = self.world.tick;
        let player = &mut self.players[pid];
        player.saved_at = tick;
        let state = player.to_nbt(self.data);
        self.saves.put(&self.world.pool, player.profile.id, state.clone());
        state
    }

    pub fn save_level(&mut self) {
        self.save_stash();
        let mode = GameMode::parse(&self.config.game_mode).unwrap_or(GameMode::Survival);
        let mut state = self.level.save(self.data, &self.config.level_name, mode as i32);
        let own = state.level.compound("RustCraft").cloned().unwrap_or_default();
        let mut portals = own.compound("portals").cloned().unwrap_or_default();
        for world in self.parked.iter().map(|realm| &realm.world).chain([&self.world]) {
            let mut known: Vec<i64> = world.portals.iter().map(|pos| pos.pack()).collect();
            known.sort_unstable();
            portals.put(world.dim.name(), known);
        }
        let own = own.with("saga", self.saga.store()).with("dragon", self.lair.store());
        state.level.put("RustCraft", own.with("portals", portals));
        state.scoreboard = Compound::new().with("DataVersion", self.data.data_version).with("data", self.board.save());
        let storage = self.storage.clone();
        self.world.pool.spawn(Priority::Low, move || {
            if let Err(e) = storage.save_records(state) {
                crate::error!("World information not saved: {e}");
            }
        });
    }

    /// Queues the saving of everything that changed.
    pub fn save_all(&mut self) -> usize {
        self.players.ids().into_iter().for_each(|pid| {
            self.save_player(pid);
        });
        self.save_level();
        let mut count = 0;
        self.everywhere(|server| {
            let (tracker, entities) = (&server.tracker, &server.entities);
            count += server.world.save_all(&|pos| crate::entity::loose(tracker, entities, pos));
        });
        count
    }

    /// Changed chunks of all dimensions that are not on the disk yet
    fn unsaved(&self) -> usize {
        self.world.unsaved() + self.parked.iter().map(|realm| realm.world.unsaved()).sum::<usize>()
    }

    fn shutdown(&mut self) {
        let reason = self.stop.clone().unwrap_or_default();
        info!("Stopping the server");
        self.maps.halt();
        for join in self.joining.drain(..) {
            join.link.fail(&reason);
        }
        for pid in self.players.ids() {
            self.kick(pid, &Text::new(reason.as_str()));
        }
        self.with_plugins(|plugin, server| plugin.on_disable(server));
        let chunks = self.save_all();
        info!("Saving {}", crate::commands::count(chunks, "chunk", "chunks"));
        let deadline = Instant::now() + Duration::from_secs(120);
        while self.unsaved() > 0 && Instant::now() < deadline {
            match self.events.recv_timeout(Duration::from_millis(200)) {
                Ok(Event::World(dim, done)) => self.visit(dim, |server| server.world.finish(done)),
                Ok(_) => {}
                // What was changed during a running write now gets its turn.
                Err(_) => {
                    self.save_all();
                }
            }
        }
        if self.unsaved() > 0 {
            warning!("{} chunks could not be saved", self.unsaved());
        }
        self.parked.clear();
        if let Some(pool) = Arc::get_mut(&mut self.world.pool) {
            pool.finish();
        }
        self.maps.save_all();
        self.world.sync();
        info!("Everything saved");
    }

    /// Free place at the player's own or the general spawn point.
    pub fn spawn_position(&self, own: Option<BlockPos>) -> [f64; 3] {
        if let Some(bed) = own
            && let Some(pos) = self.beside_bed(bed)
        {
            return pos;
        }
        let spawn = self.level.spawn;
        let free = |y: i32| {
            (0..2).all(|d| {
                let state = self.world.block(spawn.offset(0, y - spawn.y + d, 0));
                self.data.collision(state).is_empty() && self.data.fluid[usize::from(state)] == 0
            })
        };
        let firm = |y: i32| !self.data.collision(self.world.block(spawn.offset(0, y - spawn.y - 1, 0))).is_empty();
        let above = (spawn.y..rc_world::chunk::MAX_Y).find(|y| free(*y));
        let below =
            above.and_then(|top| (rc_world::chunk::MIN_Y + 1..=top).rev().take_while(|y| free(*y)).find(|y| firm(*y)));
        let y = below.or(above).unwrap_or(spawn.y);
        [f64::from(spawn.x) + 0.5, f64::from(y), f64::from(spawn.z) + 0.5]
    }

    /// Calls a hook of all extensions. Events triggered meanwhile do not reach them again.
    pub fn with_plugins(&mut self, mut call: impl FnMut(&mut dyn crate::plugins::Plugin, &mut Self)) {
        if self.plugins.is_empty() {
            return;
        }
        let mut plugins = std::mem::take(&mut self.plugins);
        self.plugins_busy = true;
        for plugin in plugins.iter_mut() {
            call(plugin, self);
        }
        self.plugins_busy = false;
        self.plugins = plugins;
    }
}
