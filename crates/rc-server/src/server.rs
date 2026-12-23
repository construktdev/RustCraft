//! Der Spieltakt: 20-mal je Sekunde Eingaben, Spieler, Welt und Ausgabe.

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
use rc_world::storage::Storage;
use rc_world::{ChunkPos, ItemStack};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::Event;
use crate::access::Access;
use crate::blocks::Tables;
use crate::commands::Source;
use crate::config::Config;
use crate::entity::{Entities, Kind};
use crate::level::Level;
use crate::link;
use crate::net::{self, Join, Shared};
use crate::packets::{self, Buf, game};
use crate::player::{GameMode, Player, Players, Relay};
use crate::plugins::Plugins;
use crate::pool::{Pool, Priority};
use crate::recipes::Recipes;
use crate::spawning::{Census, Habitat};
use crate::tracker::{Body, Tracker};
use crate::view::{View, square};
use crate::world::{Effect, Pid, World};

pub const TICK: Duration = Duration::from_millis(50);
/// Mehr Beitritte je Tick wuerden den Takt spuerbar bremsen.
const JOINS_PER_TICK: usize = 12;
const KEEP_ALIVE: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(30);
pub const OVERWORLD: &str = "minecraft:overworld";

/// Haeufig gebrauchte Kennungen aus den Registries.
pub struct Ids {
    pub player: i32,
    pub item: i32,
    pub falling_block: i32,
    pub tnt: i32,
    pub clock: i32,
    pub dimension: i32,
}

impl Ids {
    fn new(data: &GameData) -> Result<Self, String> {
        let find = |registry: &str, name: &str| {
            data.registry_id(registry, name).ok_or_else(|| format!("{registry}: {name} fehlt in den Spieldaten"))
        };
        let entity = |name| find("minecraft:entity_type", name);
        Ok(Self {
            player: entity("minecraft:player")?,
            item: entity("minecraft:item")?,
            falling_block: entity("minecraft:falling_block")?,
            tnt: entity("minecraft:tnt")?,
            clock: find("minecraft:world_clock", OVERWORLD)?,
            dimension: find("minecraft:dimension_type", OVERWORLD)?,
        })
    }
}

/// Kennung der Leiste mit den Serverwerten. Sie muss nur je Client eindeutig sein.
const BOSS_BAR: Uuid = Uuid(0x5275_7374_4372_6166_7442_6f73_7342_6172);

/// Laufzeitmessung fuer `/tps` und `/mspt`.
pub struct Stats {
    /// Dauer der letzten Ticks
    ticks: VecDeque<Duration>,
    /// Dauer von je 20 Ticks samt Wartezeit
    seconds: VecDeque<Duration>,
    mark: Instant,
    count: u32,
    pub started: Instant,
    /// Gleitendes Mittel je Abschnitt des Ticks in Millisekunden
    phases: [f64; PHASES.len()],
}

/// Abschnitte eines Ticks in der Reihenfolge, in der sie laufen.
const PHASES: [&str; 9] = [
    "Beitritte und Chunks",
    "Erweiterungen",
    "Eingaben",
    "Spieler",
    "Welt",
    "Entitaeten",
    "Bewegung und Bloecke senden",
    "Sicht und Chunks senden",
    "Fenster und Versand",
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

    /// Verbucht die Zeit seit `mark` und beginnt den naechsten Abschnitt.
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

    /// Ticks je Sekunde im Schnitt der letzten `seconds` Sekunden.
    pub fn tps(&self, seconds: usize) -> f64 {
        let recent = self.seconds.iter().rev().take(seconds);
        let (count, total) = recent.fold((0u32, Duration::ZERO), |(n, sum), d| (n + 1, sum + *d));
        if count == 0 { 20.0 } else { (f64::from(count) * 20.0 / total.as_secs_f64()).min(20.0) }
    }

    /// Mittel, 95. Perzentil und Hoechstwert der letzten `ticks` Ticks in Millisekunden.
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

/// Schreibt Spielstaende im Hintergrund, je Spieler immer den neuesten zuletzt.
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
        // Erst sperren, dann den Stand holen: ein aelterer Auftrag kann so nie den
        // neueren ueberschreiben.
        let _guard = self.shards[(id.0 % 16) as usize].lock();
        let Some(state) = self.pending.lock().remove(&id) else { return };
        if let Err(e) = self.storage.save_player(id, state) {
            crate::error!("Spielstand {id} nicht gespeichert: {e}");
        }
    }
}

/// Wechsel einer Entitaet in einen anderen Chunk, nach dem Versand abzuarbeiten.
pub struct Move {
    body: Body,
    id: i32,
    from: ChunkPos,
    to: ChunkPos,
}

/// Begrenzt den Aufwand fuer Wegfindung je Tick.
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
    pub players: Players,
    pub entities: Entities,
    pub habitats: Vec<Habitat>,
    pub census: Census,
    /// So viele Wege duerfen Wesen in diesem Tick noch suchen.
    pub routes: u32,
    pub tracker: Tracker,
    pub moves: Vec<Move>,
    pub level: Level,
    pub rng: Rng,
    pub plugins: Plugins,
    pub stats: Stats,
    pub ids: Ids,
    pub furnaces: FxHashSet<BlockPos>,
    pub stop: Option<String>,
    pub dir: PathBuf,
    /// Skripte zu Beginn des naechsten Ticks neu laden
    pub reload_plugins: bool,
    /// Gerade laeuft ein Haken einer Erweiterung.
    pub plugins_busy: bool,
    joining: VecDeque<Box<Join>>,
    /// Spielstaende kuerzlich Gegangener. Neuer als alles, was noch von der Platte kommt.
    recent: FxHashMap<Uuid, (u64, Compound)>,
    saves: Arc<Saves>,
    simulated: Vec<ChunkPos>,
    next_entity: i32,
    pub tree: Vec<Buf>,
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
        let mut server = Self {
            ids: Ids::new(parts.data)?,
            tables: Tables::new(parts.data),
            recipes: Recipes::new(parts.data),
            data: parts.data,
            config: parts.config,
            access: parts.access,
            net: parts.net,
            storage: parts.storage,
            events: parts.events,
            world: parts.world,
            players: Players::default(),
            entities: Entities::default(),
            habitats: Habitat::load(parts.data),
            census: Census::default(),
            routes: 0,
            tracker: Tracker::new(threshold),
            moves: Vec::new(),
            level: parts.level,
            rng: Rng::new(rand::random()),
            plugins: parts.plugins,
            stats: Stats::new(),
            furnaces: FxHashSet::default(),
            stop: None,
            dir: parts.dir,
            reload_plugins: false,
            plugins_busy: false,
            joining: VecDeque::new(),
            recent: FxHashMap::default(),
            saves: Arc::new(saves),
            simulated: Vec::new(),
            next_entity: 0,
            tree: Vec::new(),
        };
        server.world.tick = server.level.age.unsigned_abs();
        server.tree = (0..=4).map(|level| server.command_tree(level)).collect();
        // Die Umgebung des Einstiegspunkts bleibt dauerhaft geladen.
        let radius = server.config.settings.performance.pregenerate_spawn_radius;
        let center = ChunkPos::of(server.level.spawn);
        square(center, radius.clamp(0, 32)).for_each(|pos| server.world.retain(pos));
        Ok(server)
    }

    /// Chunks, in denen gerade etwas geschieht.
    pub fn simulated(&mut self) -> &mut Vec<ChunkPos> {
        &mut self.simulated
    }

    pub fn next_entity_id(&mut self) -> i32 {
        self.next_entity = self.next_entity.wrapping_add(1).max(1);
        self.next_entity
    }

    /// Bereitet die Umgebung des Einstiegspunkts vor, bevor Spieler kommen.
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
        info!("Einstiegsbereich bereit: {total} Chunks in {:.2} s", start.elapsed().as_secs_f64());
    }

    pub fn run(&mut self) {
        let mut next = Instant::now();
        (self.stats.mark, self.stats.count) = (next, 0);
        // Ein eigener Faden weckt auf die Millisekunde genau. Das Warten auf den
        // Ereigniskanal allein waere unter Windows nur auf etwa 15 ms genau.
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
                warning!("Der Server kommt nicht hinterher und ueberspringt {behind} Ticks");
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
            Event::World(done) => self.world.finish(done),
            Event::Console(line) => self.execute(&mut Source::Console, &line),
            Event::Remote { command, reply } => self.execute(&mut Source::Remote(reply), &command),
            Event::Task(task) => task(self),
            Event::Stop => self.stop = Some("Server wird beendet".into()),
        }
    }

    pub fn tick(&mut self) {
        let start = Instant::now();
        while let Ok(event) = self.events.try_recv() {
            self.handle(event);
            // Bei Ueberlast nicht den ganzen Tick mit Ergebnissen verbringen.
            if start.elapsed() > TICK / 4 {
                break;
            }
        }
        self.world.tick += 1;
        let tick = self.world.tick;
        let mut mark = start;
        for _ in 0..JOINS_PER_TICK {
            let Some(join) = self.joining.pop_front() else { break };
            self.join(*join);
        }
        self.settle_chunks();
        self.stats.lap(0, &mut mark);
        if std::mem::take(&mut self.reload_plugins) {
            self.reload_scripts();
        }
        self.with_plugins(|plugin, server| plugin.on_tick(server));
        self.stats.lap(1, &mut mark);

        self.process_input();
        self.stats.lap(2, &mut mark);
        for pid in self.players.ids() {
            self.tick_player(pid);
        }
        self.stats.lap(3, &mut mark);
        self.tick_world();
        self.stats.lap(4, &mut mark);
        self.populate();
        self.routes = MAX_ROUTES;
        self.tick_entities();
        self.apply_effects();
        self.tick_time();
        self.stats.lap(5, &mut mark);

        self.publish_blocks();
        self.relay_players();
        self.tracker.flush(&mut self.players);
        self.stats.lap(6, &mut mark);
        self.update_sight();
        self.stream_chunks();
        self.stats.lap(7, &mut mark);
        self.sync_windows();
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

    /// Setzt die gesammelten Folgen von Blockaenderungen um.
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
            }
        }
    }

    /// Nimmt neu geladene Chunks in Betrieb und raeumt hinter entladenen auf.
    fn settle_chunks(&mut self) {
        for pos in std::mem::take(&mut self.world.arrived) {
            self.restore_entities(pos);
            if self.world.newborn.remove(&pos) {
                self.first_herds(pos);
            }
            self.world.resume_ticks(pos);
            let Some(live) = self.world.live(pos) else { continue };
            let furnaces = live.chunk.block_entities.iter().filter(|(_, e)| match e {
                rc_world::chunk::BlockEntity::Furnace(f) => f.burn_left > 0 || !f.items[0].is_empty(),
                _ => false,
            });
            let furnaces: Vec<BlockPos> = furnaces.map(|(key, _)| live.chunk.entity_pos(*key)).collect();
            self.furnaces.extend(furnaces);
        }
        for pos in std::mem::take(&mut self.world.gone) {
            if !self.world.is_loaded(pos) {
                self.forget_entities(pos);
            }
        }
    }

    fn tick_world(&mut self) {
        let tick = self.world.tick;
        self.world.run_updates(&self.tables, &mut self.rng);
        if tick.is_multiple_of(20) || self.simulated.is_empty() {
            self.world.simulated(&mut self.simulated);
        }
        // Je Tick ein Viertel der Chunks mit vierfacher Zahl an Versuchen: gleiche
        // Wachstumsrate bei deutlich weniger Speicherzugriffen.
        let quarter = (tick % 4) as usize;
        let chunks: Vec<ChunkPos> = self.simulated.iter().skip(quarter).step_by(4).copied().collect();
        let picks = self.level.rules.random_tick_speed.min(4096) * 4;
        if picks > 0 {
            self.world.random_ticks(&self.tables, &chunks, picks, &mut self.rng);
        }
        self.tick_furnaces();
    }

    fn tick_time(&mut self) {
        let was_raining = self.level.rain > 0.2;
        if self.level.advance(&mut self.rng) {
            let raining = self.level.rain > 0.2;
            if raining != was_raining {
                self.broadcast(&packets::game_event(if raining { game::RAIN_START } else { game::RAIN_STOP }, 0.0));
            }
            self.broadcast(&packets::game_event(game::RAIN_LEVEL, self.level.rain));
            self.broadcast(&packets::game_event(game::THUNDER_LEVEL, self.level.thunder));
        }
        self.tick_sleep();
        if self.world.tick.is_multiple_of(20) {
            self.broadcast(&self.time_packet());
        }
    }

    pub fn time_packet(&self) -> Buf {
        let rate = if self.level.rules.advance_time { 1.0 } else { 0.0 };
        packets::time(self.level.age, self.ids.clock, self.level.clock, rate)
    }

    /// Schickt Blockaenderungen an alle, die den Chunk haben.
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

    /// Meldet Bewegung und Aussehen aller Spieler an ihre Beobachter.
    fn relay_players(&mut self) {
        let tick = self.world.tick;
        for pid in self.players.ids() {
            let player = &mut self.players[pid];
            let Some(cell) = player.cell else { continue };
            let next = Relay::new(player.pos, player.yaw, player.pitch, player.ground);
            let last = player.relay;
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
            // Jeder zweite Tick genuegt, der Client gleitet zwischen den Punkten.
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

    /// Pakete, die eine Bewegung von `last` nach `next` beschreiben.
    pub fn move_packets(&self, entity: i32, last: &Relay, next: &Relay, yaw: f32, pitch: f32) -> Vec<Buf> {
        let ids = &self.data.packets.play_out;
        let delta: [i64; 3] = std::array::from_fn(|i| next.pos[i] - last.pos[i]);
        let turned = (next.yaw, next.pitch) != (last.yaw, last.pitch);
        let mut out = Vec::with_capacity(2);
        if delta.iter().any(|d| d.abs() > 32_000) {
            // Zu weit fuer eine Differenz: vollstaendiger Ort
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

    /// Bringt nach allen Bewegungen in Ordnung, wer wen sieht.
    fn update_sight(&mut self) {
        // Erst wandern die Sichtbaren, danach die Beobachter. Vor dem zweiten Schritt
        // kennt dadurch jeder Client genau die Mitglieder seiner alten Umgebung.
        for step in std::mem::take(&mut self.moves) {
            let exists = match step.body {
                Body::Entity(index) => self.entities.get(index).is_some_and(|e| e.id == step.id),
                Body::Player(pid) => self.players.get(pid).is_some_and(|p| p.entity == step.id),
            };
            self.transfer(step.body, step.id, Some(step.from), exists.then_some(step.to));
        }
        let ids = self.players.ids();
        for pid in &ids {
            let player = &mut self.players[*pid];
            let hidden = player.mode == GameMode::Spectator || player.dead.is_some_and(|at| self.world.tick > at + 20);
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
            if (player.view.center, player.view.radius) == (center, radius) {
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

    /// Meldet einen Wechsel an alle, fuer die etwas erscheint oder verschwindet.
    fn transfer(&mut self, body: Body, id: i32, from: Option<ChunkPos>, to: Option<ChunkPos>) {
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
        // Reihum anfangen, damit bei Gedraenge nicht immer dieselben zuerst dran sind.
        let ids = self.players.ids();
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
        let (tracker, entities) = (&self.tracker, &self.entities);
        self.world.maintain(autosave, unload, &|pos| crate::entity::loose(tracker, entities, pos));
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
                Some((_, sent)) if now.duration_since(sent) > TIMEOUT => out.push((pid, "Zeitueberschreitung")),
                None if now.duration_since(player.last_keep_alive) > KEEP_ALIVE => {
                    let id = rand::random::<i64>();
                    player.keep_alive = Some((id, now));
                    player.last_keep_alive = now;
                    player.out.send(packets::keep_alive(id));
                }
                _ => {}
            }
            if idle > 0 && tick - player.active > idle && player.level == 0 {
                out.push((pid, "Du warst zu lange untaetig"));
            }
        }
        for (pid, reason) in out {
            self.kick(pid, &Text::new(reason));
        }
        // Alle 30 Sekunden die Verbindungsqualitaet in der Spielerliste auffrischen.
        if tick % 600 == 0 && !self.players.is_empty() {
            let mut packet = packets::info_update(0x10, self.players.len());
            for (_, player) in self.players.iter() {
                packet.uuid(player.profile.id);
                packet.varint(player.ping);
            }
            self.broadcast(&packet);
        }
    }

    /// Setzt die Messwerte des Servers in einen Text aus den Einstellungen ein.
    fn fill_figures(&self, text: &str) -> String {
        let memory = memory_stats::memory_stats().map_or(0, |stats| stats.physical_mem);
        text.replace("{online}", &self.players.len().to_string())
            .replace("{max}", &self.config.max_players.to_string())
            .replace("{tps}", &format!("{:.1}", self.stats.tps(5)))
            .replace("{mspt}", &format!("{:.1}", self.stats.mspt(100).0))
            .replace("{ram}", &(memory >> 20).to_string())
    }

    /// Leiste mit den Serverwerten. Fuellung und Farbe folgen der Tickrate.
    fn update_boss_bar(&mut self) {
        if self.players.is_empty() {
            return;
        }
        let text = &self.config.settings.chat.boss_bar;
        if text.is_empty() {
            // Erst nach einem `/reload` kann noch jemand eine Leiste sehen.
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
        let show = link::shared(threshold, &packets::boss_bar_show(BOSS_BAR, &title, progress, color));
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
            // Gleiche Pings ergeben dasselbe Paket.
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

    // ---- Nachrichten --------------------------------------------------------------

    /// Schickt ein Paket an alle Spieler.
    pub fn broadcast(&mut self, payload: &[u8]) {
        let frame = link::shared(self.config.compression_threshold, payload);
        for (_, player) in self.players.iter_mut() {
            player.out.shared(frame.clone());
        }
    }

    /// Nachricht an alle und ins Protokoll.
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
        debug_assert!(id.is_some(), "unbekannter Klang {name}");
        id
    }

    /// Klang eines Blocks fuer alle in der Naehe.
    pub fn block_sound(&mut self, pos: BlockPos, id: i32, volume: f32, pitch: f32) {
        let at = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
        let seed = self.rng.next_u64() as i64;
        let packet = packets::sound(id, packets::sound::BLOCKS, at, (volume + 1.0) / 2.0, pitch * 0.8, seed);
        self.tracker.emit(ChunkPos::of(pos), &packet);
    }

    // ---- Kommen und Gehen -----------------------------------------------------------

    fn join(&mut self, join: Join) {
        if join.link.is_closed() {
            return;
        }
        let id = join.profile.id;
        let same = |p: &Player| p.profile.id == id || p.name().eq_ignore_ascii_case(&join.profile.name);
        let double: Vec<Pid> = self.players.iter().filter(|(_, p)| same(p)).map(|(pid, _)| pid).collect();
        for old in double {
            self.kick(old, &Text::new("Du hast dich von einem anderen Ort aus angemeldet"));
        }
        let level = self.access.read().level(id);
        // Was gerade erst gespeichert wurde, ist neuer als der Stand von der Platte.
        let saved = self.recent.remove(&id).map(|(_, state)| state).or_else(|| join.saved.clone());
        let entity = self.next_entity_id();
        let mut player = Player::new(entity, &join, level, self.config.compression_threshold, self.world.tick);
        let placed = saved.as_ref().is_some_and(|tag| player.load_nbt(self.data, tag));
        if saved.is_none() || self.config.force_game_mode {
            player.mode = GameMode::parse(&self.config.game_mode).unwrap_or(GameMode::Survival);
        }
        if player.health <= 0.0 {
            // Wer tot gegangen ist, beginnt am Einstiegspunkt.
            (player.health, player.food, player.saturation, player.fire) = (20.0, 20, 5.0, 0);
        } else if placed {
            player.ground = true;
        }
        if !placed || saved.as_ref().and_then(|t| t.double("Health")).is_some_and(|h| h <= 0.0) {
            player.pos = self.spawn_position(player.respawn);
            player.yaw = self.level.spawn_yaw;
        }
        player.flying &= player.mode.may_fly();
        let ip = if self.config.log_ips { player.link.addr.to_string() } else { "<IP verborgen>".into() };
        let at = player.block();
        let pid = self.players.insert(player);
        self.welcome(pid);
        info!("{}[{ip}] ist beigetreten ({at}, Entitaet {entity})", join.profile.name);
        let message = self.config.settings.chat.join_message.replace("{name}", &join.profile.name);
        if !message.is_empty() {
            self.broadcast(&packets::system_chat(&Text::legacy(&message), false));
        }
        self.with_plugins(|plugin, server| plugin.on_join(server, pid));
    }

    /// Alle Pakete, die ein Client zum Einstieg braucht.
    fn welcome(&mut self, pid: Pid) {
        let radius = self.config.view_distance;
        let mut login = Vec::with_capacity(128);
        login.varint(self.data.packets.play_out.login);
        login.extend_from_slice(&self.players[pid].entity.to_be_bytes());
        login.boolean(self.level.hardcore);
        login.varint(1);
        login.string(OVERWORLD);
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
        out.send(tree);
        let abilities = player.abilities();
        let out = &mut player.out;
        out.send(abilities);
        out.send(packets::held_slot(player.held));
        // Stufe 0 bis 4 schaltet im Client etwa den Spielmoduswechsler frei.
        out.send(packets::entity_event(player.entity, 24 + player.level.min(4)));
        out.send(packets::spawn_point(OVERWORLD, spawn, yaw));
        out.send(time);
        if rain > 0.0 {
            out.send(packets::game_event(game::RAIN_START, 0.0));
            out.send(packets::game_event(game::RAIN_LEVEL, rain));
            out.send(packets::game_event(game::THUNDER_LEVEL, thunder));
        }
        if instant {
            out.send(packets::game_event(game::INSTANT_RESPAWN, 1.0));
        }
        self.introduce(pid);
        let player = &mut self.players[pid];
        let (pos, yaw, pitch) = (player.pos, player.yaw, player.pitch);
        player.out.send(packets::game_event(game::AWAIT_CHUNKS, 0.0));
        self.teleport(pid, pos, yaw, pitch);
        self.refresh_player(pid);
    }

    fn write_spawn_info(&self, pid: Pid, out: &mut Buf) {
        let player = &self.players[pid];
        out.varint(self.ids.dimension);
        out.string(OVERWORLD);
        out.extend_from_slice(&hashed_seed(self.level.seed).to_be_bytes());
        out.varint(player.mode as i32);
        out.varint(0);
        out.boolean(false);
        out.boolean(self.config.flat);
        out.boolean(false);
        out.varint(0);
        out.varint(63);
    }

    /// Setzt den Client nach dem Tod oder fuer einen Neubeginn zurueck.
    pub fn send_respawn(&mut self, pid: Pid) {
        let mut packet = Vec::with_capacity(64);
        packet.varint(self.data.packets.play_out.respawn);
        self.write_spawn_info(pid, &mut packet);
        packet.push(0);
        let player = &mut self.players[pid];
        player.out.send(packet);
        player.out.send(packets::game_event(game::AWAIT_CHUNKS, 0.0));
    }

    /// Macht den Neuen mit allen bekannt und umgekehrt.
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

    /// Uebertraegt Inventar, Werte und Eigenschaften vollstaendig.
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

    /// Trennt einen Spieler mit einer Begruendung.
    pub fn kick(&mut self, pid: Pid, reason: &Text) {
        if let Some(player) = self.players.get_mut(pid) {
            player.out.send(packets::disconnect(reason));
            player.link.finish(&mut player.out);
            player.link.reason.lock().get_or_insert_with(|| reason.plain());
        }
        self.leave(pid);
    }

    /// Entfernt einen Spieler und sichert seinen Stand.
    pub fn leave(&mut self, pid: Pid) {
        if self.players.get(pid).is_none() {
            return;
        }
        self.with_plugins(|plugin, server| plugin.on_quit(server, pid));
        if self.players.get(pid).is_none() {
            return;
        }
        self.close_window(pid, false);
        self.wake(pid);
        self.stop_digging(pid);
        let state = self.save_player(pid);
        let id = self.players[pid].profile.id;
        self.recent.insert(id, (self.world.tick, state));
        if let Some(cell) = self.players[pid].cell.take() {
            let entity = self.players[pid].entity;
            self.tracker.remove(cell, Body::Player(pid));
            self.transfer(Body::Player(pid), entity, Some(cell), None);
        }
        let view = std::mem::take(&mut self.players[pid].view);
        self.release_view(pid, view);
        let Some(player) = self.players.remove(pid) else { return };
        let reason = player.link.reason.lock().clone().unwrap_or_else(|| "Verbindung getrennt".into());
        player.link.fail(&reason);
        info!("{} ist gegangen: {}", player.name(), crate::log::clean(&reason));
        self.broadcast(&packets::info_remove(&[id]));
        let message = self.config.settings.chat.quit_message.replace("{name}", player.name());
        if !message.is_empty() && self.stop.is_none() {
            self.broadcast(&packets::system_chat(&Text::legacy(&message), false));
        }
    }

    fn release_view(&mut self, pid: Pid, mut view: View) {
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

    pub fn save_level(&self) {
        let mode = GameMode::parse(&self.config.game_mode).unwrap_or(GameMode::Survival);
        let state = self.level.save(self.data, &self.config.level_name, mode as i32);
        let storage = self.storage.clone();
        self.world.pool.spawn(Priority::Low, move || {
            if let Err(e) = storage.save_records(state) {
                crate::error!("Angaben zur Welt nicht gespeichert: {e}");
            }
        });
    }

    /// Beauftragt das Speichern von allem Geaenderten.
    pub fn save_all(&mut self) -> usize {
        self.players.ids().into_iter().for_each(|pid| {
            self.save_player(pid);
        });
        self.save_level();
        let (tracker, entities) = (&self.tracker, &self.entities);
        self.world.save_all(&|pos| crate::entity::loose(tracker, entities, pos))
    }

    fn shutdown(&mut self) {
        let reason = self.stop.clone().unwrap_or_default();
        info!("Server wird beendet");
        for join in self.joining.drain(..) {
            join.link.fail(&reason);
        }
        for pid in self.players.ids() {
            self.kick(pid, &Text::new(reason.as_str()));
        }
        self.with_plugins(|plugin, server| plugin.on_disable(server));
        let chunks = self.save_all();
        info!("Speichere {}", crate::commands::count(chunks, "Chunk", "Chunks"));
        let deadline = Instant::now() + Duration::from_secs(120);
        while self.world.unsaved() > 0 && Instant::now() < deadline {
            match self.events.recv_timeout(Duration::from_millis(200)) {
                Ok(Event::World(done)) => self.world.finish(done),
                Ok(_) => {}
                // Was waehrend eines laufenden Schreibvorgangs geaendert wurde, kommt nun dran.
                Err(_) => {
                    self.save_all();
                }
            }
        }
        if self.world.unsaved() > 0 {
            warning!("{} Chunks konnten nicht gespeichert werden", self.world.unsaved());
        }
        self.world.pool.finish();
        self.world.sync();
        info!("Alles gespeichert");
    }

    /// Freier Platz am eigenen oder allgemeinen Einstiegspunkt.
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

    /// Ruft einen Haken aller Erweiterungen auf. Waehrenddessen ausgeloeste Ereignisse
    /// erreichen sie nicht erneut.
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
