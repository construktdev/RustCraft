//! Kommandozeile, Aufbau aller Teile und geordnetes Ende.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, unbounded};
use parking_lot::RwLock;
use rc_data::GameData;
use rc_protocol::crypto::ServerKey;
use rc_world::chunk::AntiXray;
use rc_world::generator::Generator;
use rc_world::storage::Storage;

use crate::access::Access;
use crate::config::Config;
use crate::level::{self, Level};
use crate::net::{self, Shared};
use crate::plugins::{Plugin, Plugins};
use crate::pool::Pool;
use crate::server::{Parts, Server};
use crate::world::{Setup, World};
use crate::{Event, log, rcon};

const VERSION: &str = "26.3";
const HELP: &str = "\
RustCraft, ein Minecraft-kompatibler Server

Aufruf:
  rustcraft [--dir ORDNER] [--data DATEI]     Server starten
  rustcraft setup [OPTIONEN]                  Spieldaten einmalig vorbereiten

Optionen fuer setup:
  --version VERSION       Spielversion (Vorgabe: 26.3)
  --minecraft-dir ORDNER  Spielordner des Launchers
  --server-jar DATEI      offizielles Server-JAR statt einer Client-Installation
  --java DATEI            Java ab Version 25 (JDK)
  --out DATEI             Zieldatei (Vorgabe: data/VERSION.rcdata)";

#[derive(Default)]
struct Options {
    setup: bool,
    help: bool,
    version: bool,
    dir: Option<PathBuf>,
    data: Option<PathBuf>,
    out: Option<PathBuf>,
    source: rc_data::setup::Options,
}

fn parse(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} braucht einen Wert"));
        match arg.as_str() {
            "setup" => options.setup = true,
            "-h" | "--help" | "help" => options.help = true,
            // Ohne Wert dahinter fragt --version nach dem Stand des Programms.
            "-V" => options.version = true,
            "--version" if !options.setup => options.version = true,
            "--version" => options.source.version = value()?,
            "--dir" => options.dir = Some(value()?.into()),
            "--data" => options.data = Some(value()?.into()),
            "--out" => options.out = Some(value()?.into()),
            "--minecraft-dir" => options.source.minecraft_dir = Some(value()?.into()),
            "--server-jar" => options.source.server_jar = Some(value()?.into()),
            "--java" => options.source.java = Some(value()?.into()),
            "nogui" | "--nogui" => {}
            other => return Err(format!("Unbekannte Angabe `{other}`. Hilfe zeigt --help")),
        }
    }
    Ok(options)
}

/// Startet den Server mit den genannten Erweiterungen und kehrt nach dem Beenden zurueck.
pub fn launch(plugins: Vec<Box<dyn Plugin>>) -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    if options.help {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if options.version {
        println!("RustCraft {} (Vorgabe: Minecraft {VERSION})", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let result = if options.setup { setup(options) } else { serve(options, plugins) };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn setup(options: Options) -> Result<(), String> {
    let mut source = options.source;
    if source.version.is_empty() {
        source.version = VERSION.into();
    }
    let target = options.out.unwrap_or_else(|| PathBuf::from(format!("data/{}.rcdata", source.version)));
    let raw = rc_data::setup::run(&source, &mut |line| println!("{line}"))?;
    rc_data::save(&raw, &target)?;
    println!(
        "Fertig: {} Bloecke, {} Gegenstaende, {} Rezepte in {}",
        raw.blocks.len(),
        raw.items.len(),
        raw.recipes.len(),
        target.display()
    );
    println!("Die Datei stammt aus deiner Spielinstallation und ist nur fuer dich, bitte nicht weitergeben.");
    Ok(())
}

/// Neueste Datendatei im Serverordner, im aktuellen Ordner oder neben dem Programm.
fn find_data(dir: &Path) -> Option<PathBuf> {
    let program = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.to_owned()));
    let places =
        [Some(dir.join("data")), Some(PathBuf::from("data")), program.as_ref().map(|p| p.join("data")), program];
    places.into_iter().flatten().find_map(|place| {
        let entries = std::fs::read_dir(place).ok()?;
        let files = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "rcdata"));
        files.max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
    })
}

fn open_level(data: &'static GameData, config: &Config, storage: &Storage) -> Result<(Level, Generator), String> {
    let wanted = if config.flat { format!("flat:{}", config.generator_settings) } else { "terrain".to_owned() };
    let build = |kind: &str, seed: i64| match kind.strip_prefix("flat:") {
        Some("") => Generator::flat(data, level::DEFAULT_LAYERS),
        Some(layers) => Generator::flat(data, layers),
        None => Generator::terrain(data, seed),
    };
    if let Some(records) = storage.load_records().map_err(|e| format!("Welt {}: {e}", config.level_name))? {
        let level = Level::load(data, records)?;
        if level.foreign {
            warning!(
                "Diese Welt hat ein anderes Programm angelegt. Neue Chunks passen dazu, solange dort das uebliche Gelaende \
                 eingestellt war."
            );
        } else if level.generator != wanted {
            warning!("Die Welt wurde als `{}` angelegt und behaelt das bei.", level.generator);
        }
        let generator = build(&level.generator, level.seed)?;
        return Ok((level, generator));
    }
    let seed = config.seed.unwrap_or_else(rand::random);
    let generator = build(&wanted, seed)?;
    let mut level = Level::new(seed, generator.find_spawn(), wanted);
    level.hardcore = config.hardcore;
    level.difficulty = level::parse_difficulty(&config.difficulty).ok_or("server.properties: unbekannte difficulty")?;
    info!("Neue Welt {} mit Startwert {seed}", config.level_name);
    Ok((level, generator))
}

fn serve(options: Options, plugins: Vec<Box<dyn Plugin>>) -> Result<(), String> {
    let start = Instant::now();
    let dir = options.dir.unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    log::init(&dir.join("logs")).map_err(|e| format!("Protokoll: {e}"))?;
    let config = Arc::new(Config::load(&dir)?);
    let path = options.data.or_else(|| find_data(&dir)).ok_or(
        "Die Spieldaten fehlen. Fuehre einmalig `rustcraft setup` aus. Dafuer braucht es eine \
         Minecraft-Installation und ein JDK ab Version 25.",
    )?;
    let data = rc_data::init(&path)?;
    info!("RustCraft {} fuer Minecraft {} (Protokoll {})", env!("CARGO_PKG_VERSION"), data.version, data.protocol);

    let access = Arc::new(RwLock::new(Access::open(&dir, config.whitelist)?));
    let root = dir.join(&config.level_name);
    let storage = Arc::new(Storage::open(&root).map_err(|e| format!("Welt {}: {e}", root.display()))?);
    let (level, generator) = open_level(data, &config, &storage)?;
    // Frueh belegen, damit ein besetzter Anschluss sofort auffaellt.
    let network = network_runtime(&config)?;
    let listeners = network.block_on(net::bind(&config.ip, config.port))?;

    let (sender, events) = unbounded();
    let shared = Shared::new(data, config.clone(), access.clone(), storage.clone(), sender.clone())?;
    let shared = Arc::new(shared);
    if config.online_mode && !config.settings.proxy.velocity {
        // Das Schluesselpaar braucht einen Moment, die Welt entsteht derweil schon.
        let shared = shared.clone();
        std::thread::spawn(move || match ServerKey::generate() {
            Ok(key) => _ = shared.key.set(key),
            Err(e) => error!("Kein Schluessel fuer die Anmeldung: {e}"),
        });
    } else if !config.online_mode && !config.settings.proxy.velocity {
        warning!("online-mode ist aus: Jeder kann sich unter jedem Namen anmelden!");
    }

    let pool = Pool::new(config.workers()).map_err(|e| format!("Hintergrundfaeden: {e}"))?;
    info!(
        "{} Hintergrundfaeden, Sichtweite {}, Simulation {}",
        pool.threads(),
        config.view_distance,
        config.simulation_distance
    );
    let world = World::new(
        data,
        Setup {
            storage: storage.clone(),
            generator: Arc::new(generator),
            events: sender.clone(),
            pool,
            xray: hidden_blocks(data, &config)?,
            threshold: config.compression_threshold,
            level: config.settings.network.compression_level,
        },
    );
    let plugins = Plugins::new(plugins);
    let mut server = Server::new(Parts {
        data,
        dir,
        config: config.clone(),
        access,
        net: shared.clone(),
        storage,
        events,
        world,
        level,
        plugins,
    })?;
    read_console(sender.clone());
    network.spawn(watch_signals(sender.clone()));
    server.prepare();
    server.enable_plugins();
    server.save_level();

    let mut addresses = Vec::new();
    for listener in listeners {
        addresses.push(listener.local_addr().map_err(|e| e.to_string())?.to_string());
        network.spawn(net::listen(shared.clone(), listener));
    }
    if let Some((port, password)) = &config.rcon {
        for listener in network.block_on(net::bind(&config.ip, *port)).map_err(|e| format!("RCON: {e}"))? {
            network.spawn(rcon::listen(listener, password.as_str().into(), sender.clone()));
        }
        info!("RCON auf Port {port}");
    }
    let addresses = addresses.join(" und ");
    info!("Bereit auf {addresses} nach {:.2} s. Hilfe mit `help`", start.elapsed().as_secs_f64());
    server.run();
    network.shutdown_timeout(Duration::from_secs(2));
    Ok(())
}

fn hidden_blocks(data: &GameData, config: &Config) -> Result<Option<AntiXray>, String> {
    let settings = &config.settings.anti_xray;
    if !settings.enabled {
        return Ok(None);
    }
    let find = |name: &String| data.block_id(name).ok_or_else(|| format!("rustcraft.toml: Unbekannter Block `{name}`"));
    let blocks = settings.hidden_blocks.iter().map(find).collect::<Result<Vec<u16>, _>>()?;
    Ok(Some(AntiXray::new(data, blocks)))
}

fn network_runtime(config: &Config) -> Result<tokio::runtime::Runtime, String> {
    let threads = match config.settings.performance.network_threads {
        0 => std::thread::available_parallelism().map_or(2, |n| (n.get() / 4).clamp(1, 8)),
        n => n.min(64),
    };
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .thread_name("Netzwerk")
        .enable_all()
        .build()
        .map_err(|e| format!("Netzwerk: {e}"))
}

fn read_console(events: Sender<Event>) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            // Ohne Konsole, etwa als Dienst, endet die Eingabe sofort. Der Server laeuft weiter.
            let Ok(line) = line else { return };
            if !line.trim().is_empty() && events.send(Event::Console(line)).is_err() {
                return;
            }
        }
    });
}

/// Strg+C, geschlossene Fenster und Herunterfahren beenden den Server geordnet.
async fn watch_signals(events: Sender<Event>) {
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown};
        let signals = (ctrl_c(), ctrl_break(), ctrl_close(), ctrl_shutdown());
        let (Ok(mut stop), Ok(mut pause), Ok(mut close), Ok(mut shutdown)) = signals else { return };
        tokio::select! {
            _ = stop.recv() => {}
            _ = pause.recv() => {}
            _ = close.recv() => {}
            _ = shutdown.recv() => {}
        }
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let signals = (signal(SignalKind::interrupt()), signal(SignalKind::terminate()));
        let (Ok(mut stop), Ok(mut terminate)) = signals else { return };
        tokio::select! {
            _ = stop.recv() => {}
            _ = terminate.recv() => {}
        }
    }
    let _ = events.send(Event::Stop);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Result<Options, String> {
        parse(text.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn command_line() {
        let options = args("setup --version 26.3 --java C:/jdk/java.exe --out x.rcdata").unwrap();
        assert!(options.setup && options.source.version == "26.3" && options.out.is_some());
        assert!(args("--version").unwrap().version);
        assert!(args("--dir").is_err() && args("--unsinn").is_err());
        assert!(args("nogui --dir run").unwrap().dir.is_some());
    }
}
