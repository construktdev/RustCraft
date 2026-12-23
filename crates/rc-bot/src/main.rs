//! Lasttest: viele Clients gleichzeitig, dazu die Messwerte beider Seiten.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::BufMut;
use rand::RngExt;
use rc_bot::Client;
use rc_bot::rcon::Rcon;
use rc_data::GameData;
use rc_data::ids::PlayIn;
use rc_protocol::{BlockPos, Reader};

const HELP: &str = "\
Lasttest fuer RustCraft

  rc-bot [Optionen]

  --addr HOST:PORT        Server (127.0.0.1:25565)
  --bots ZAHL             gleichzeitige Clients (50)
  --seconds ZAHL          Messdauer nach dem letzten Beitritt (20)
  --mode idle|crowd|explore|build
                          stehen, im Pulk laufen, in alle Richtungen fliegen, bauen (crowd)
  --view ZAHL             Sichtweite der Clients (8)
  --join-ms ZAHL          Abstand zwischen zwei Beitritten (20)
  --radius ZAHL           Groesse des Pulks in Bloecken (32)
  --speed ZAHL            Fluggeschwindigkeit bei explore in Bloecken je Tick (1.0)
  --rcon HOST:PORT        zusaetzlich /tps und /mspt des Servers abfragen
  --rcon-password TEXT
  --data DATEI            Spieldaten (data/26.3.rcdata)

Der Server braucht dafuer online-mode=false sowie in rustcraft.toml unter [network]
connection-throttle-ms = 0 und ein hohes max-connections-per-ip. Fuer explore und
build muss gamemode=creative eingestellt sein.";

const TICK: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Idle,
    Crowd,
    Explore,
    Build,
}

#[derive(Clone)]
struct Plan {
    data: &'static GameData,
    addr: String,
    mode: Mode,
    view: i8,
    radius: f64,
    speed: f64,
}

#[derive(Default)]
struct Stats {
    joined: AtomicU64,
    lost: AtomicU64,
    bytes: AtomicU64,
    packets: AtomicU64,
    chunks: AtomicU64,
    moves: AtomicU64,
    setbacks: AtomicU64,
    actions: AtomicU64,
    /// Millisekunden bis zum Spielbeginn und bis alle Chunks der Sichtweite da sind
    join: Mutex<Vec<f64>>,
    view: Mutex<Vec<f64>>,
    /// Laufzeit einer Rueckfrage in Millisekunden
    ping: Mutex<Vec<f64>>,
    reasons: Mutex<Vec<String>>,
    measuring: AtomicBool,
    stop: AtomicBool,
}

struct Bot {
    client: Client,
    index: usize,
    home: [f64; 3],
    heading: f64,
    ticks: u64,
    chunks: usize,
    seen_all: bool,
    placed: Option<BlockPos>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let (mut addr, mut bots, mut seconds, mut mode, mut view) =
        ("127.0.0.1:25565".to_owned(), 50usize, 20u64, Mode::Crowd, 8i8);
    let (mut join_ms, mut radius, mut speed) = (20u64, 32.0f64, 1.0f64);
    let (mut rcon, mut password) = (None, String::new());
    let mut path = PathBuf::from("data/26.3.rcdata");
    while let Some(name) = args.next() {
        if name == "--help" {
            println!("{HELP}");
            return Ok(());
        }
        let value = args.next().ok_or_else(|| format!("{name}: Wert fehlt"))?;
        let bad = || format!("{name}: {value} ist ungueltig");
        match name.as_str() {
            "--addr" => addr = value,
            "--bots" => bots = value.parse().map_err(|_| bad())?,
            "--seconds" => seconds = value.parse().map_err(|_| bad())?,
            "--view" => view = value.parse().map_err(|_| bad())?,
            "--join-ms" => join_ms = value.parse().map_err(|_| bad())?,
            "--radius" => radius = value.parse().map_err(|_| bad())?,
            "--speed" => speed = value.parse().map_err(|_| bad())?,
            "--rcon" => rcon = Some(value),
            "--rcon-password" => password = value,
            "--data" => path = value.into(),
            "--mode" => {
                mode = match value.as_str() {
                    "idle" => Mode::Idle,
                    "crowd" => Mode::Crowd,
                    "explore" => Mode::Explore,
                    "build" => Mode::Build,
                    _ => return Err(bad()),
                }
            }
            _ => return Err(format!("Unbekannte Option {name}\n\n{HELP}")),
        }
    }
    let plan = Plan { data: rc_data::init(&path)?, addr, mode, view, radius, speed };
    let mut rcon = match rcon {
        Some(addr) => Some(Rcon::connect(&addr, &password).map_err(|e| format!("RCON {addr}: {e}"))?),
        None => None,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let stats = Arc::new(Stats::default());

    let mut tasks = Vec::new();
    for index in 0..bots {
        tasks.push(runtime.spawn(live(plan.clone(), index, stats.clone())));
        std::thread::sleep(Duration::from_millis(join_ms));
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let settled = |stats: &Stats| (stats.joined.load(Relaxed) + stats.lost.load(Relaxed)) as usize >= bots;
    while !settled(&stats) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Der erste Andrang ist vorbei, ab hier zaehlt der Dauerbetrieb.
    std::thread::sleep(Duration::from_secs(2));
    let before = [&stats.bytes, &stats.packets, &stats.chunks, &stats.moves].map(|v| v.load(Relaxed));
    stats.measuring.store(true, Relaxed);
    let start = Instant::now();
    std::thread::sleep(Duration::from_secs(seconds));
    let took = start.elapsed().as_secs_f64();
    let after = [&stats.bytes, &stats.packets, &stats.chunks, &stats.moves].map(|v| v.load(Relaxed));
    let [bytes, packets, chunks, moves] = std::array::from_fn(|i| (after[i] - before[i]) as f64 / took);

    let server = rcon
        .as_mut()
        .map(|rcon| -> std::io::Result<String> { Ok(format!("{}\n{}", rcon.run("tps")?, rcon.run("mspt")?)) });
    stats.stop.store(true, Relaxed);
    runtime.block_on(async {
        for task in tasks {
            let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
        }
    });

    let count = |v: &AtomicU64| v.load(Relaxed);
    println!("{} von {bots} Clients im Spiel, {} getrennt", count(&stats.joined), count(&stats.lost));
    println!("Beitritt bis Spielbeginn: {}", spread(&stats.join));
    println!("Beitritt bis volle Sicht: {}", spread(&stats.view));
    println!("Rueckfrage im Dauerbetrieb: {}", spread(&stats.ping));
    println!(
        "Empfangen je Sekunde: {:.1} MiB, {packets:.0} Pakete, {chunks:.0} Chunks, {moves:.0} Bewegungen",
        bytes / 1024.0 / 1024.0
    );
    println!("Handlungen: {}, zurueckgesetzt: {}", count(&stats.actions), count(&stats.setbacks));
    if let Ok(reasons) = stats.reasons.lock() {
        reasons.iter().take(5).for_each(|reason| println!("Trennung: {reason}"));
    }
    match server {
        Some(Ok(text)) => println!("--- Server\n{text}"),
        Some(Err(e)) => println!("RCON: {e}"),
        None => {}
    }
    Ok(())
}

fn spread(values: &Mutex<Vec<f64>>) -> String {
    let mut values = values.lock().map(|v| v.clone()).unwrap_or_default();
    if values.is_empty() {
        return "keine Werte".into();
    }
    values.sort_by(f64::total_cmp);
    let at = |share: f64| values[((values.len() - 1) as f64 * share).round() as usize];
    format!("Median {:.1} ms, 95 % {:.1} ms, 99 % {:.1} ms, Hoechstwert {:.1} ms", at(0.5), at(0.95), at(0.99), at(1.0))
}

fn note(list: &Mutex<Vec<f64>>, since: Instant) {
    if let Ok(mut list) = list.lock() {
        list.push(since.elapsed().as_secs_f64() * 1000.0);
    }
}

async fn live(plan: Plan, index: usize, stats: Arc<Stats>) {
    if let Err(reason) = play(&plan, index, &stats).await {
        stats.lost.fetch_add(1, Relaxed);
        if let Ok(mut reasons) = stats.reasons.lock() {
            reasons.push(format!("Bot{index}: {reason}"));
        }
    }
}

async fn play(plan: &Plan, index: usize, stats: &Stats) -> Result<(), String> {
    let started = Instant::now();
    let client = Client::join(plan.data, &plan.addr, &format!("Bot{index}"), plan.view).await?;
    let heading = index as f64 * 2.399_963;
    let mut bot = Bot { client, index, home: [0.0; 3], heading, ticks: 0, chunks: 0, seen_all: false, placed: None };
    let ids = &plan.data.packets.play_out;
    let all = (2 * plan.view as usize + 1).pow(2);
    let mut clock = tokio::time::interval(TICK);
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let epoch = Instant::now();
    let mut received = 0;
    while !stats.stop.load(Relaxed) {
        let id = tokio::select! {
            id = bot.client.next() => Some(id?),
            _ = clock.tick() => None,
        };
        let Some(id) = id else {
            if bot.client.pos.is_some() {
                act(plan, &mut bot, stats, epoch)?;
                bot.client.flush().await?;
            }
            continue;
        };
        stats.packets.fetch_add(1, Relaxed);
        stats.bytes.fetch_add(bot.client.received - received, Relaxed);
        received = bot.client.received;
        if id == ids.level_chunk_with_light {
            stats.chunks.fetch_add(1, Relaxed);
            bot.chunks += 1;
            if bot.chunks >= all && !bot.seen_all {
                bot.seen_all = true;
                note(&stats.view, started);
            }
        } else if id == ids.move_entity_pos || id == ids.move_entity_pos_rot || id == ids.entity_position_sync {
            stats.moves.fetch_add(1, Relaxed);
        } else if id == ids.pong_response {
            let sent = Reader::new(bot.client.body()).i64().unwrap_or(0) as u64;
            if stats.measuring.load(Relaxed) {
                note(&stats.ping, epoch + Duration::from_micros(sent));
            }
        } else if id == ids.player_position {
            let first = bot.client.pos.is_none();
            bot.client.answer(id).await?;
            if first {
                stats.joined.fetch_add(1, Relaxed);
                note(&stats.join, started);
                bot.home = bot.client.pos.unwrap_or_default();
                prepare(plan, &mut bot)?;
            } else {
                stats.setbacks.fetch_add(1, Relaxed);
                // Vor einem Berg: hoeher hinaus oder drumherum
                bot.home[1] += 10.0;
                bot.heading += 0.3;
            }
            continue;
        }
        bot.client.answer(id).await?;
    }
    Ok(())
}

fn prepare(plan: &Plan, bot: &mut Bot) -> Result<(), String> {
    match plan.mode {
        // Der Server prueft die Geschwindigkeit, Fliegen ist im Kreativmodus erlaubt.
        Mode::Explore => bot.client.queue(PlayIn::PlayerAbilities, |out| out.put_u8(2)),
        Mode::Build => {
            let stone = plan.data.item_id("minecraft:stone").ok_or("Stein fehlt in den Spieldaten")?;
            bot.client.creative_slot(36, stone, 64)
        }
        _ => Ok(()),
    }
}

/// Ein Tick eines Clients.
fn act(plan: &Plan, bot: &mut Bot, stats: &Stats, epoch: Instant) -> Result<(), String> {
    let mut rng = rand::rng();
    bot.ticks += 1;
    let Some([x, y, z]) = bot.client.pos else { return Ok(()) };
    if (bot.ticks + bot.index as u64).is_multiple_of(20) {
        let now = epoch.elapsed().as_micros() as i64;
        bot.client.queue(PlayIn::PingRequest, |out| out.put_i64(now))?;
    }
    match plan.mode {
        Mode::Idle => {
            if bot.ticks.is_multiple_of(20) {
                bot.client.walk_to([x, y, z], 0.0, true)?;
            }
        }
        Mode::Crowd => {
            if rng.random_bool(0.05) {
                bot.heading += rng.random_range(-1.0..1.0);
            }
            let (dx, dz) = (x - bot.home[0], z - bot.home[2]);
            if dx.hypot(dz) > plan.radius {
                bot.heading = (-dz).atan2(-dx);
            }
            let to = [x + bot.heading.cos() * 0.2, y, z + bot.heading.sin() * 0.2];
            bot.client.walk_to(to, bot.heading.to_degrees() as f32 - 90.0, true)?;
            if rng.random_bool(0.05) {
                stats.actions.fetch_add(1, Relaxed);
                bot.client.queue(PlayIn::Punch, |_| {})?;
            }
        }
        Mode::Explore => {
            // Erst ueber das Gelaende steigen, dann geradeaus.
            let to = if y < bot.home[1] + 70.0 {
                [x, y + 2.0, z]
            } else {
                [x + bot.heading.cos() * plan.speed, y, z + bot.heading.sin() * plan.speed]
            };
            bot.client.walk_to(to, 0.0, false)?;
        }
        Mode::Build => {
            if (bot.ticks + bot.index as u64).is_multiple_of(4) {
                stats.actions.fetch_add(1, Relaxed);
                if let Some(pos) = bot.placed.take() {
                    bot.client.dig(pos)?;
                } else {
                    let ground = BlockPos::new(
                        x.floor() as i32 + rng.random_range(1..4),
                        y.floor() as i32 - 1,
                        z.floor() as i32 + rng.random_range(-3..4),
                    );
                    bot.client.use_on(ground)?;
                    bot.placed = Some(BlockPos::new(ground.x, ground.y + 1, ground.z));
                }
            }
            if bot.ticks.is_multiple_of(20) {
                bot.client.walk_to([x, y, z], 0.0, true)?;
            }
        }
    }
    Ok(())
}
