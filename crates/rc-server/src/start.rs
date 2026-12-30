//! Command line, setup of all parts and orderly shutdown.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, unbounded};
use parking_lot::RwLock;
use rc_data::GameData;
use rc_protocol::crypto::ServerKey;
use rc_world::Dim;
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
RustCraft, a Minecraft-compatible server

Usage:
  rustcraft [--dir FOLDER] [--data FILE]      Start the server
  rustcraft setup [OPTIONS]                   Only prepare the game data

The first start prepares the game data by itself. Options for this, with or without setup:
  --minecraft-dir FOLDER  Game folder of the launcher
  --server-jar FILE       Official server JAR instead of a client installation
  --java FILE             Java version 25 or later (JDK)
  --out FILE              Target file (default: data/VERSION.rcdata)

Only with setup:
  --version VERSION       Game version (default: 26.3)";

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
        let mut value = || args.next().ok_or_else(|| format!("{arg} requires a value"));
        match arg.as_str() {
            "setup" => options.setup = true,
            "-h" | "--help" | "help" => options.help = true,
            // Without a value after it, --version asks for the version of the program.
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
            other => return Err(format!("Unknown argument `{other}`. --help shows the usage")),
        }
    }
    Ok(options)
}

/// Starts the server with the given extensions and returns after it stops.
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
        println!("RustCraft {} (default: Minecraft {VERSION})", env!("CARGO_PKG_VERSION"));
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
    prepare(options.source, options.out, &mut |line| println!("{line}")).map(drop)
}

/// Creates the data file from the game installation and returns its path.
fn prepare(
    mut source: rc_data::setup::Options,
    out: Option<PathBuf>,
    log: &mut dyn FnMut(&str),
) -> Result<PathBuf, String> {
    if source.version.is_empty() {
        source.version = VERSION.into();
    }
    let target = out.unwrap_or_else(|| PathBuf::from(format!("data/{}.rcdata", source.version)));
    let raw = rc_data::setup::run(&source, log)?;
    rc_data::save(&raw, &target)?;
    log(&format!(
        "Done: {} blocks, {} items, {} recipes in {}",
        raw.blocks.len(),
        raw.items.len(),
        raw.recipes.len(),
        target.display()
    ));
    log("The file comes from your game installation and is only for you, please do not redistribute it.");
    Ok(target)
}

/// Loads the game data. If it is missing or was written by an older RustCraft, it is prepared
/// first. A file chosen with `--data` is never replaced.
fn load_data(
    dir: &Path,
    chosen: Option<PathBuf>,
    mut source: rc_data::setup::Options,
    out: Option<PathBuf>,
) -> Result<&'static GameData, String> {
    if let Some(path) = chosen {
        return rc_data::init(&path);
    }
    let found = out.clone().filter(|p| p.is_file()).or_else(|| find_data(dir));
    let target = match found {
        Some(path) => match rc_data::init(&path) {
            Ok(data) => return Ok(data),
            Err(e) => {
                source.version = rc_data::outdated(&path).ok_or(e)?;
                info!("The game data comes from an older RustCraft and is prepared again. This takes a minute or two.");
                Some(out.unwrap_or(path))
            }
        },
        None => {
            info!("First start: preparing the game data. This takes a minute or two and happens only once.");
            out
        }
    };
    let path = prepare(source, target, &mut |line| info!("{line}")).map_err(|e| {
        format!(
            "The game data could not be prepared: {e}\n\
             This requires a JDK of version 25 or later and either Minecraft {VERSION}, started once in the launcher, \
             or the official server JAR (--server-jar FILE)."
        )
    })?;
    rc_data::init(&path)
}

/// Newest data file in the server folder, in the current folder or next to the program.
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
    let build = |kind: &str, seed: i64, structures: bool| match kind.strip_prefix("flat:") {
        Some("") => Generator::flat(data, level::DEFAULT_LAYERS),
        Some(layers) => Generator::flat(data, layers),
        None => Generator::terrain(data, seed, structures),
    };
    if let Some(records) = storage.load_records().map_err(|e| format!("World {}: {e}", config.level_name))? {
        let level = Level::load(data, records)?;
        if level.foreign {
            warning!(
                "This world was created by another program. New chunks match it as long as the usual terrain \
                 was configured there."
            );
        } else if level.generator != wanted {
            warning!("The world was created as `{}` and stays that way.", level.generator);
        }
        let generator = build(&level.generator, level.seed, level.structures)?;
        return Ok((level, generator));
    }
    let seed = config.seed.unwrap_or_else(rand::random);
    let generator = build(&wanted, seed, config.structures)?;
    let mut level = Level::new(seed, generator.find_spawn(), wanted);
    level.structures = config.structures;
    level.hardcore = config.hardcore;
    level.difficulty = level::parse_difficulty(&config.difficulty).ok_or("server.properties: unknown difficulty")?;
    info!("New world {} with seed {seed}", config.level_name);
    Ok((level, generator))
}

fn serve(options: Options, plugins: Vec<Box<dyn Plugin>>) -> Result<(), String> {
    let dir = options.dir.unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    log::init(&dir.join("logs")).map_err(|e| format!("Log: {e}"))?;
    let config = Arc::new(Config::load(&dir)?);
    let start = Instant::now();
    let data = load_data(&dir, options.data, options.source, options.out)?;
    info!("RustCraft {} for Minecraft {} (protocol {})", env!("CARGO_PKG_VERSION"), data.version, data.protocol);

    let access = Arc::new(RwLock::new(Access::open(&dir, config.whitelist)?));
    let root = dir.join(&config.level_name);
    let storage = Arc::new(Storage::open(&root).map_err(|e| format!("World {}: {e}", root.display()))?);
    let (level, generator) = open_level(data, &config, &storage)?;
    // Bind early, so that an occupied port is noticed immediately.
    let network = network_runtime(&config)?;
    let listeners = network.block_on(net::bind(&config.ip, config.port))?;

    let (sender, events) = unbounded();
    let shared = Shared::new(data, config.clone(), access.clone(), storage.clone(), sender.clone())?;
    let shared = Arc::new(shared);
    if config.online_mode && !config.settings.proxy.velocity {
        // The key pair takes a moment, meanwhile the world is already being created.
        let shared = shared.clone();
        std::thread::spawn(move || match ServerKey::generate() {
            Ok(key) => _ = shared.key.set(key),
            Err(e) => error!("No key for logins: {e}"),
        });
    } else if !config.online_mode && !config.settings.proxy.velocity {
        warning!("online-mode is off: anyone can log in under any name!");
    }

    let pool = Pool::new(config.workers()).map_err(|e| format!("Background threads: {e}"))?;
    info!(
        "{} background threads, view distance {}, simulation {}",
        pool.threads(),
        config.view_distance,
        config.simulation_distance
    );
    let pool = Arc::new(pool);
    let xray = hidden_blocks(data, &config)?.map(Arc::new);
    let build = |dim: Dim, generator: Generator| {
        let setup = Setup {
            dim,
            storage: storage.clone(),
            generator: Arc::new(generator),
            events: sender.clone(),
            pool: pool.clone(),
            xray: xray.clone(),
            threshold: config.compression_threshold,
            level: config.settings.network.compression_level,
        };
        World::new(data, setup)
    };
    let world = build(Dim::Overworld, generator);
    let mut others = Vec::new();
    if config.allow_nether {
        others.push(build(Dim::Nether, Generator::nether(data, level.seed, level.structures)?));
    }
    if config.allow_end {
        others.push(build(Dim::End, Generator::end(data, level.seed, level.structures)?));
    }
    drop(pool);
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
        others,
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
        info!("RCON on port {port}");
    }
    let addresses = addresses.join(" and ");
    info!("Ready on {addresses} after {:.2} s. Type `help` for help", start.elapsed().as_secs_f64());
    server.run();
    network.shutdown_timeout(Duration::from_secs(2));
    Ok(())
}

fn hidden_blocks(data: &GameData, config: &Config) -> Result<Option<AntiXray>, String> {
    let settings = &config.settings.anti_xray;
    if !settings.enabled {
        return Ok(None);
    }
    let find = |name: &String| data.block_id(name).ok_or_else(|| format!("rustcraft.toml: unknown block `{name}`"));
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
        .thread_name("Network")
        .enable_all()
        .build()
        .map_err(|e| format!("Network: {e}"))
}

fn read_console(events: Sender<Event>) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            // Without a console, for example as a service, the input ends immediately. The server
            // keeps running.
            let Ok(line) = line else { return };
            if !line.trim().is_empty() && events.send(Event::Console(line)).is_err() {
                return;
            }
        }
    });
}

/// Ctrl+C, closed windows and shutting down stop the server in an orderly way.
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
        assert!(args("--dir").is_err() && args("--nonsense").is_err());
        assert!(args("nogui --dir run").unwrap().dir.is_some());
    }
}
