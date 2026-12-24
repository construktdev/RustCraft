//! `rustcraft setup`: derives the game data from an existing installation.
//!
//! Procedure: find the installation and JDK, start the official data generator contained in the
//! game as well as our own extractor, convert the result and delete the intermediate files again.
//! The installation is only read.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::import::import;
use crate::raw::RawData;

const EXTRACTOR: &str = include_str!("../../../tools/java/Extractor.java");
const JAVA: &str = if cfg!(windows) { "java.exe" } else { "java" };
const JAVAC: &str = if cfg!(windows) { "javac.exe" } else { "javac" };

#[derive(Default)]
pub struct Options {
    pub version: String,
    /// Game folder of the launcher. The default is the usual location of the operating system.
    pub minecraft_dir: Option<PathBuf>,
    /// Use the official server JAR instead of a client installation.
    pub server_jar: Option<PathBuf>,
    pub java: Option<PathBuf>,
}

type Result<T> = std::result::Result<T, String>;

pub fn run(options: &Options, log: &mut dyn FnMut(&str)) -> Result<RawData> {
    let work = env::temp_dir().join(format!("rustcraft-setup-{}", std::process::id()));
    fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    let result = run_in(&work, options, log);
    // The folder was created by us above and contains only intermediate results.
    let _ = fs::remove_dir_all(&work);
    result
}

fn run_in(work: &Path, options: &Options, log: &mut dyn FnMut(&str)) -> Result<RawData> {
    let generated = work.join("generated");
    fs::create_dir_all(&generated).map_err(|e| e.to_string())?;
    let arguments = |command: &mut Command| {
        command.args(["--reports", "--server", "--output"]).arg(&generated).current_dir(work);
    };

    let (java, classpath) = if let Some(jar) = &options.server_jar {
        let jar = fs::canonicalize(jar).map_err(|e| format!("{}: {e}", jar.display()))?;
        let java = find_java(options.java.as_deref(), 25)?;
        log(&format!("Java: {}", java.display()));
        log("Starting the official data generator from the server JAR ...");
        let repository = work.join("bundler");
        let mut command = Command::new(&java);
        command
            .arg(format!("-DbundlerRepoDir={}", repository.display()))
            .arg("-DbundlerMainClass=net.minecraft.data.Main")
            .arg("-jar")
            .arg(strip_verbatim(&jar));
        arguments(&mut command);
        execute(command, "Data generator")?;
        let mut jars = Vec::new();
        collect_jars(&repository, &mut jars);
        (java, join_classpath(&jars)?)
    } else {
        let game = match &options.minecraft_dir {
            Some(dir) => dir.clone(),
            None => {
                default_game_dir().ok_or("No game folder found. Please specify --minecraft-dir or --server-jar.")?
            }
        };
        let (jars, required) = client_classpath(&game, &options.version)?;
        let java = find_java(options.java.as_deref(), required)?;
        log(&format!("Installation: {} (version {})", game.display(), options.version));
        log(&format!("Java: {}", java.display()));
        let classpath = join_classpath(&jars)?;
        log("Starting the official data generator ...");
        let mut command = Command::new(&java);
        command.arg("-Xmx2G").arg("-cp").arg(&classpath).arg("net.minecraft.data.Main");
        arguments(&mut command);
        execute(command, "Data generator")?;
        (java, classpath)
    };

    log("Reading block properties ...");
    let source = work.join("Extractor.java");
    let extracted = work.join("extract.json");
    fs::write(&source, EXTRACTOR).map_err(|e| e.to_string())?;
    let mut command = Command::new(&java);
    command.arg("-Xmx2G").arg("-cp").arg(&classpath).arg(&source).arg(&extracted).current_dir(work);
    execute(command, "Extractor")?;

    log("Converting the data ...");
    let text = fs::read_to_string(&extracted).map_err(|e| format!("Extractor returned no data: {e}"))?;
    let info: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let version = &info["version"];
    import(
        &generated,
        &extracted,
        (
            version["id"].as_str().unwrap_or(&options.version),
            version["protocol"].as_i64().ok_or("Protocol version missing")? as i32,
            version["data"].as_i64().ok_or("Data version missing")? as i32,
        ),
    )
}

fn execute(mut command: Command, what: &str) -> Result<()> {
    let output = command.output().map_err(|e| format!("{what} could not be started: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(15)..].join("\n");
    Err(format!("{what} reports an error ({}):\n{tail}", output.status))
}

pub fn default_game_dir() -> Option<PathBuf> {
    let dir = if cfg!(windows) {
        PathBuf::from(env::var_os("APPDATA")?).join(".minecraft")
    } else if cfg!(target_os = "macos") {
        PathBuf::from(env::var_os("HOME")?).join("Library/Application Support/minecraft")
    } else {
        PathBuf::from(env::var_os("HOME")?).join(".minecraft")
    };
    dir.is_dir().then_some(dir)
}

/// Class path according to the launcher's version description and the required Java version.
fn client_classpath(game: &Path, version: &str) -> Result<(Vec<PathBuf>, u32)> {
    let dir = game.join("versions").join(version);
    let jar = dir.join(format!("{version}.jar"));
    if !jar.is_file() {
        return Err(format!(
            "Version {version} is not installed in {}. Start it once in the launcher or specify --server-jar.",
            game.display()
        ));
    }
    let text = fs::read_to_string(dir.join(format!("{version}.json"))).map_err(|e| e.to_string())?;
    let meta: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let mut jars = vec![jar];
    for library in meta["libraries"].as_array().into_iter().flatten() {
        let Some(path) = library["downloads"]["artifact"]["path"].as_str() else { continue };
        let path = path.split('/').fold(game.join("libraries"), |p, part| p.join(part));
        // Libraries of other operating systems are missing locally and are not needed.
        if path.is_file() {
            jars.push(path);
        }
    }
    Ok((jars, meta["javaVersion"]["majorVersion"].as_u64().unwrap_or(25) as u32))
}

fn join_classpath(jars: &[PathBuf]) -> Result<OsString> {
    env::join_paths(jars).map_err(|e| e.to_string())
}

fn collect_jars(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jars(&path, out);
        } else if path.extension().is_some_and(|e| e == "jar") {
            out.push(path);
        }
    }
}

/// Java cannot cope with the `\\?\` prefix from `canonicalize`.
fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    text.strip_prefix(r"\\?\").map_or_else(|| path.to_path_buf(), PathBuf::from)
}

/// Looks for a JDK of version `required` or later. A plain JRE is not enough because the extractor
/// is started from source.
fn find_java(explicit: Option<&Path>, required: u32) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return if path.is_file() { Ok(path.to_path_buf()) } else { Err(format!("{} does not exist", path.display())) };
    }
    let mut homes: Vec<PathBuf> = env::var_os("JAVA_HOME").map(PathBuf::from).into_iter().collect();
    for entry in env::var_os("PATH").map(|p| env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default() {
        if entry.join(JAVAC).is_file()
            && let Some(home) = entry.parent()
        {
            homes.push(home.to_path_buf());
        }
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        for variable in ["ProgramFiles", "ProgramW6432"] {
            if let Some(base) = env::var_os(variable).map(PathBuf::from) {
                for vendor in ["Java", "Eclipse Adoptium", "Amazon Corretto", "Zulu", "Microsoft", "BellSoft"] {
                    roots.push(base.join(vendor));
                }
            }
        }
    } else {
        roots.extend(["/usr/lib/jvm", "/Library/Java/JavaVirtualMachines", "/opt/java"].map(PathBuf::from));
    }
    if let Some(home) = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME")) {
        let home = PathBuf::from(home);
        roots.push(home.join(".jdks"));
        // Per-user installations on macOS, for example from IntelliJ IDEA
        roots.push(home.join("Library/Java/JavaVirtualMachines"));
    }
    for root in roots {
        for entry in fs::read_dir(root).into_iter().flatten().flatten() {
            homes.push(entry.path());
            homes.push(entry.path().join("Contents").join("Home"));
        }
    }
    // The lowest matching version is most likely the one the game was tested with.
    homes
        .into_iter()
        .filter(|home| home.join("bin").join(JAVAC).is_file())
        .filter_map(|home| Some((java_version(&home)?, home.join("bin").join(JAVA))))
        .filter(|(version, _)| *version >= required)
        .min_by_key(|(version, _)| *version)
        .map(|(_, path)| path)
        .ok_or_else(|| format!("No JDK {required} or newer found. Specify its path with --java."))
}

fn java_version(home: &Path) -> Option<u32> {
    let release = fs::read_to_string(home.join("release")).ok()?;
    let line = release.lines().find_map(|l| l.strip_prefix("JAVA_VERSION="))?;
    line.trim_matches('"').split(['.', '-', '+']).next()?.parse().ok()
}
