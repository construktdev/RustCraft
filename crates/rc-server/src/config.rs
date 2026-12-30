//! Settings: `server.properties` for the usual ones, `rustcraft.toml` for everything that would be
//! in Paper's own configuration files.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};

const PROPERTIES: &str = "server.properties";
const SETTINGS: &str = "rustcraft.toml";
const ICON: &str = "server-icon.png";

/// Keys and defaults in the order in which they are written.
const DEFAULTS: &[(&str, &str)] = &[
    ("server-ip", ""),
    ("server-port", "25565"),
    ("motd", "A RustCraft server"),
    ("max-players", "100"),
    ("online-mode", "true"),
    ("white-list", "false"),
    ("level-name", "world"),
    ("level-seed", ""),
    ("level-type", "minecraft:normal"),
    ("generator-settings", ""),
    ("generate-structures", "true"),
    ("gamemode", "survival"),
    ("force-gamemode", "false"),
    ("difficulty", "easy"),
    ("hardcore", "false"),
    ("allow-nether", "true"),
    ("allow-end", "true"),
    ("pvp", "true"),
    ("spawn-protection", "16"),
    ("view-distance", "10"),
    ("simulation-distance", "8"),
    ("network-compression-threshold", "256"),
    ("player-idle-timeout", "0"),
    ("allow-flight", "false"),
    ("enable-command-block", "false"),
    ("op-permission-level", "4"),
    ("enable-status", "true"),
    ("hide-online-players", "false"),
    ("log-ips", "true"),
    ("enable-rcon", "false"),
    ("rcon.port", "25575"),
    ("rcon.password", ""),
];

#[derive(Clone, Debug)]
pub struct Config {
    /// One or more addresses, empty = all
    pub ip: String,
    pub port: u16,
    pub motd: String,
    /// Image for the server list as a `data:` address
    pub icon: Option<String>,
    pub max_players: usize,
    pub online_mode: bool,
    pub whitelist: bool,
    pub level_name: String,
    pub seed: Option<i64>,
    pub flat: bool,
    pub allow_nether: bool,
    pub allow_end: bool,
    pub generator_settings: String,
    pub structures: bool,
    pub game_mode: String,
    pub force_game_mode: bool,
    pub difficulty: String,
    pub hardcore: bool,
    pub pvp: bool,
    pub spawn_protection: i32,
    pub view_distance: i32,
    pub simulation_distance: i32,
    pub compression_threshold: Option<usize>,
    pub idle_minutes: u32,
    pub allow_flight: bool,
    pub command_blocks: bool,
    pub op_level: u8,
    pub enable_status: bool,
    pub hide_players: bool,
    pub log_ips: bool,
    pub rcon: Option<(u16, String)>,
    pub settings: Settings,
}

macro_rules! section {
    ($(#[$meta:meta])* $name:ident { $($(#[$doc:meta])* $field:ident: $ty:ty = $default:expr),* $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, Serialize, Deserialize)]
        #[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
        pub struct $name { $($(#[$doc])* pub $field: $ty,)* }

        impl Default for $name {
            fn default() -> Self {
                Self { $($field: $default,)* }
            }
        }
    };
}

section!(Settings {
    performance: Performance = Performance::default(),
    anti_xray: AntiXraySettings = AntiXraySettings::default(),
    network: Network = Network::default(),
    proxy: Proxy = Proxy::default(),
    chat: Chat = Chat::default(),
    game: Game = Game::default(),
});

section!(Performance {
    /// 0 = automatic
    worker_threads: usize = 0,
    /// 0 = automatic
    network_threads: usize = 0,
    entity_tracking_chunks: i32 = 6,
    max_chunks_per_tick: f32 = 40.0,
    autosave_seconds: u64 = 300,
    unload_after_seconds: u64 = 20,
    pregenerate_spawn_radius: i32 = 6,
});

section!(AntiXraySettings {
    enabled: bool = true,
    hidden_blocks: Vec<String> = [
        "coal_ore", "deepslate_coal_ore", "iron_ore", "deepslate_iron_ore", "copper_ore", "deepslate_copper_ore",
        "gold_ore", "deepslate_gold_ore", "redstone_ore", "deepslate_redstone_ore", "lapis_ore",
        "deepslate_lapis_ore", "diamond_ore", "deepslate_diamond_ore", "emerald_ore", "deepslate_emerald_ore",
        "chest", "spawner", "ancient_debris",
    ].map(str::to_owned).to_vec(),
});

section!(Network {
    compression_level: u32 = 4,
    /// The server disconnects clients that send more packets per second.
    max_packets_per_second: u32 = 800,
    /// Minimum interval between two logins from the same address, 0 = off
    connection_throttle_ms: u64 = 2000,
    /// 0 = any number
    max_connections_per_ip: usize = 8,
    /// Service that confirms logins when online-mode is on.
    session_server: String = "https://sessionserver.mojang.com".into(),
});

section!(Proxy {
    /// Velocity "modern forwarding"
    velocity: bool = false,
    velocity_secret: String = String::new(),
});

section!(Chat {
    /// Placeholders: {name}, {message}
    format: String = "<{name}> {message}".into(),
    join_message: String = "&e{name} joined the game".into(),
    quit_message: String = "&e{name} left the game".into(),
    /// Placeholders: {online}, {max}, {tps}, {mspt}, {ram} in MB, {ping}
    tab_header: String = "&6&lRustCraft".into(),
    tab_footer: String = "&7TPS &a{tps} &8| &7MSPT &a{mspt} &8| &7Ping &a{ping} ms".into(),
    /// Bar at the top of the screen, empty = off. Placeholders as above, only without {ping}
    boss_bar: String = "&7RAM &a{ram} MB &8| &7TPS &a{tps}".into(),
    messages_per_ten_seconds: u32 = 12,
});

section!(Game { item_despawn_seconds: u32 = 300, max_entity_items_per_chunk: usize = 400 });

const SETTINGS_HEADER: &str = "\
# RustCraft settings. Missing entries are filled in with defaults.
# Changes take effect after a restart, [chat] and [game] already after /reload.

";

impl Config {
    /// Reads both files and creates missing ones with defaults.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join(PROPERTIES);
        let text = match read_properties(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut values = parse_properties(&text);
        let missing: Vec<_> = DEFAULTS.iter().filter(|(key, _)| !values.contains_key(*key)).collect();
        if !missing.is_empty() {
            let mut out = if text.is_empty() { "# RustCraft server properties\n".into() } else { text };
            if !out.ends_with('\n') {
                out.push('\n');
            }
            for (key, value) in missing {
                out.push_str(&format!("{key}={value}\n"));
                values.insert((*key).into(), (*value).into());
            }
            fs::write(&path, out).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        let mut config = Self::from_values(&values, Self::load_settings(dir)?)?;
        match fs::read(dir.join(ICON)).map(|png| encode_icon(&png)) {
            Ok(Ok(icon)) => config.icon = Some(icon),
            Ok(Err(e)) => warning!("{ICON} is not used: {e}"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warning!("{ICON}: {e}"),
        }
        Ok(config)
    }

    /// Changes a value in `server.properties`, everything else stays.
    pub fn set_property(dir: &Path, key: &str, value: &str) -> Result<(), String> {
        let path = dir.join(PROPERTIES);
        let error = |e: std::io::Error| format!("{}: {e}", path.display());
        let text = read_properties(&path).map_err(error)?;
        let mut found = false;
        let mut lines: Vec<String> = Vec::new();
        for line in text.lines() {
            let name = line.split_once('=').map(|(name, _)| name.trim());
            if name == Some(key) {
                found = true;
                lines.push(format!("{key}={value}"));
            } else {
                lines.push(line.to_owned());
            }
        }
        if !found {
            lines.push(format!("{key}={value}"));
        }
        fs::write(&path, lines.join("\n") + "\n").map_err(error)
    }

    fn load_settings(dir: &Path) -> Result<Settings, String> {
        let path = dir.join(SETTINGS);
        let error = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
        match fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|e| error(&e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let settings = Settings::default();
                let body = toml::to_string(&settings).map_err(|e| error(&e))?;
                fs::write(&path, format!("{SETTINGS_HEADER}{body}")).map_err(|e| error(&e))?;
                Ok(settings)
            }
            Err(e) => Err(error(&e)),
        }
    }

    fn from_values(values: &BTreeMap<String, String>, settings: Settings) -> Result<Self, String> {
        let text = |key: &str| values.get(key).map_or("", String::as_str).trim();
        fn number<T: std::str::FromStr + PartialOrd + std::fmt::Display>(
            key: &str,
            text: &str,
            range: std::ops::RangeInclusive<T>,
        ) -> Result<T, String> {
            let value: T = text.parse().map_err(|_| format!("{PROPERTIES}: {key}={text} is not a valid number"))?;
            if range.contains(&value) {
                return Ok(value);
            }
            Err(format!("{PROPERTIES}: {key}={text} is not between {} and {}", range.start(), range.end()))
        }
        let flag = |key: &str| match text(key) {
            "true" => Ok(true),
            "false" => Ok(false),
            other => Err(format!("{PROPERTIES}: {key}={other} must be true or false")),
        };
        let level_type = rc_data::short(text("level-type")).to_owned();
        if !["normal", "default", "flat"].contains(&level_type.as_str()) {
            return Err(format!("{PROPERTIES}: level-type={level_type} is not supported (normal, flat)"));
        }
        let threshold: i32 =
            number("network-compression-threshold", text("network-compression-threshold"), -1..=65536)?;
        let rcon = match flag("enable-rcon")? {
            true if text("rcon.password").is_empty() => {
                return Err(format!("{PROPERTIES}: enable-rcon requires an rcon.password"));
            }
            true => Some((number("rcon.port", text("rcon.port"), 1..=65535)?, text("rcon.password").to_owned())),
            false => None,
        };
        if settings.proxy.velocity && settings.proxy.velocity_secret.len() < 8 {
            return Err(format!("{SETTINGS}: proxy.velocity requires the velocity-secret of the proxy"));
        }
        let name = text("level-name");
        // The world name becomes the folder name and must not lead out of the server folder.
        if name.is_empty() || name.contains(['/', '\\', ':']) || name == "." || name == ".." {
            return Err(format!("{PROPERTIES}: level-name={name} is not a valid folder name"));
        }
        Ok(Self {
            ip: text("server-ip").into(),
            port: number("server-port", text("server-port"), 0..=65535)?,
            motd: text("motd").into(),
            icon: None,
            max_players: number("max-players", text("max-players"), 1..=100_000)?,
            online_mode: flag("online-mode")?,
            whitelist: flag("white-list")?,
            level_name: name.into(),
            seed: parse_seed(text("level-seed")),
            flat: level_type == "flat",
            allow_nether: flag("allow-nether")?,
            allow_end: flag("allow-end")?,
            generator_settings: flat_layers(text("generator-settings"))?,
            structures: flag("generate-structures")?,
            game_mode: text("gamemode").into(),
            force_game_mode: flag("force-gamemode")?,
            difficulty: text("difficulty").into(),
            hardcore: flag("hardcore")?,
            pvp: flag("pvp")?,
            spawn_protection: number("spawn-protection", text("spawn-protection"), 0..=1000)?,
            view_distance: number("view-distance", text("view-distance"), 2..=32)?,
            simulation_distance: number("simulation-distance", text("simulation-distance"), 2..=32)?,
            compression_threshold: usize::try_from(threshold).ok(),
            idle_minutes: number("player-idle-timeout", text("player-idle-timeout"), 0..=100_000)?,
            allow_flight: flag("allow-flight")?,
            command_blocks: flag("enable-command-block")?,
            op_level: number("op-permission-level", text("op-permission-level"), 1..=4)?,
            enable_status: flag("enable-status")?,
            hide_players: flag("hide-online-players")?,
            log_ips: flag("log-ips")?,
            rcon,
            settings,
        })
    }

    /// Workers for generation, light, encoding and saving.
    pub fn workers(&self) -> usize {
        match self.settings.performance.worker_threads {
            0 => std::thread::available_parallelism().map_or(2, |n| n.get().saturating_sub(2).clamp(2, 32)),
            n => n.min(256),
        }
    }
}

/// Older files are written in Latin-1, where every byte is a character.
fn read_properties(path: &Path) -> std::io::Result<String> {
    let latin = |bytes: Vec<u8>| bytes.into_iter().map(char::from).collect();
    Ok(String::from_utf8(fs::read(path)?).unwrap_or_else(|e| latin(e.into_bytes())))
}

fn encode_icon(png: &[u8]) -> Result<String, &'static str> {
    if !png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x40\0\0\0\x40") {
        return Err("It must be a PNG of 64 by 64 pixels");
    }
    // The answer to the server list may have at most 32767 characters including the description.
    if png.len() > 22 * 1024 {
        return Err("It must not be larger than 22 KiB");
    }
    Ok(format!("data:image/png;base64,{}", BASE64_STANDARD.encode(png)))
}

/// Layers of a flat world for [`rc_world::generator::Generator::flat`]. Also understands the JSON
/// that the game's server expects here.
fn flat_layers(text: &str) -> Result<String, String> {
    if !text.starts_with('{') {
        return Ok(text.into());
    }
    let settings: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("{PROPERTIES}: generator-settings: {e}"))?;
    let Some(layers) = settings["layers"].as_array() else { return Ok(String::new()) };
    let layer = |l: &serde_json::Value| {
        format!("{}*{}", l["height"].as_u64().unwrap_or(1), l["block"].as_str().unwrap_or("air"))
    };
    let layers: Vec<String> = layers.iter().map(layer).collect();
    Ok(format!("{};{}", layers.join(","), settings["biome"].as_str().unwrap_or("plains")))
}

/// Number or arbitrary text, which then becomes a number through its hash as usual.
fn parse_seed(text: &str) -> Option<i64> {
    if text.is_empty() {
        return None;
    }
    Some(text.parse().unwrap_or_else(|_| {
        i64::from(text.encode_utf16().fold(0i32, |hash, c| hash.wrapping_mul(31).wrapping_add(i32::from(c))))
    }))
}

fn parse_properties(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with(['#', '!']))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim().to_owned(), unescape(value.trim())))
        .collect()
}

/// Resolves `\:`, `\=`, `\n` and `\uXXXX` as Java writes them to these files.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut units: Vec<u16> = Vec::new();
    let mut chars = text.chars();
    let flush = |units: &mut Vec<u16>, out: &mut String| {
        out.push_str(&String::from_utf16_lossy(units));
        units.clear();
    };
    while let Some(c) = chars.next() {
        if c != '\\' {
            flush(&mut units, &mut out);
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                units.push(u16::from_str_radix(&hex, 16).unwrap_or(0xFFFD));
                continue;
            }
            other => {
                flush(&mut units, &mut out);
                match other {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(c) => out.push(c),
                    None => {}
                }
            }
        }
    }
    flush(&mut units, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(changes: &[(&str, &str)]) -> BTreeMap<String, String> {
        DEFAULTS.iter().chain(changes).map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    #[test]
    fn defaults_are_valid_and_secure() {
        let config = Config::from_values(&values(&[]), Settings::default()).unwrap();
        assert!(config.online_mode && config.rcon.is_none());
        assert_eq!((config.port, config.compression_threshold), (25565, Some(256)));
        let text = toml::to_string(&Settings::default()).unwrap();
        let back: Settings = toml::from_str(&text).unwrap();
        assert_eq!(toml::to_string(&back).unwrap(), text);
    }

    #[test]
    fn mistakes_are_reported_with_the_key() {
        for (key, value) in [
            ("server-port", "abc"),
            ("view-distance", "99"),
            ("pvp", "ja"),
            ("enable-rcon", "true"),
            ("level-name", "../away"),
            ("level-type", "amplified"),
        ] {
            let error = Config::from_values(&values(&[(key, value)]), Settings::default()).unwrap_err();
            assert!(error.contains(key) || error.contains("rcon"), "{error}");
        }
        assert!(toml::from_str::<Settings>("[performance]\nunknown = 1").is_err());
    }

    /// This is how the game's server writes the file.
    #[test]
    fn files_of_the_original_server_work() {
        let load = |text: &str| {
            let mut all = values(&[]);
            all.extend(parse_properties(text));
            Config::from_values(&all, Settings::default())
        };
        let usual = r"#Minecraft server properties
accepts-transfers=false
generator-settings={}
level-type=minecraft\:flat
max-tick-time=60000
motd=A Minecraft Server
";
        let config = load(usual).unwrap();
        assert!(config.flat && config.generator_settings.is_empty());
        let layers = r#"generator-settings={"layers"\:[{"block"\:"minecraft\:stone","height"\:5},{"block"\:"sand"}],"biome"\:"minecraft\:desert"}"#;
        assert_eq!(load(layers).unwrap().generator_settings, "5*minecraft:stone,1*sand;minecraft:desert");
        assert!(load("generator-settings={broken").is_err_and(|e| e.contains("generator-settings")));
    }

    #[test]
    fn old_files_in_latin_1_stay_readable() {
        let dir = std::env::temp_dir().join(format!("rustcraft-config-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(PROPERTIES), b"motd=Caf\xE9\nown=stays\n").unwrap();
        assert_eq!(Config::load(&dir).unwrap().motd, "Café");
        Config::set_property(&dir, "white-list", "true").unwrap();
        let config = Config::load(&dir).unwrap();
        assert!(config.whitelist && config.motd == "Café");
        assert!(fs::read_to_string(dir.join(PROPERTIES)).unwrap().contains("own=stays"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_fitting_icons_are_shown() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x40\0\0\0\x40".to_vec();
        assert!(encode_icon(&png).unwrap().starts_with("data:image/png;base64,iVBORw0KGgo"));
        png[19] = 65;
        assert!(encode_icon(&png).is_err_and(|e| e.contains("64 by 64")));
        png[19] = 64;
        png.resize(30_000, 0);
        assert!(encode_icon(&png).is_err_and(|e| e.contains("KiB")));
    }

    #[test]
    fn java_escapes_and_seeds() {
        let parsed = parse_properties(
            "# x\nmotd=\\u00A7aCr\\u00e8me br\\u00fbl\\u00e9e \\: \\uD83D\\uDE00\nlevel-seed = hello\n",
        );
        assert_eq!(parsed["motd"], "§aCrème brûlée : 😀");
        assert_eq!(parse_seed(&parsed["level-seed"]), Some(99_162_322));
        assert_eq!((parse_seed("-12"), parse_seed("")), (Some(-12), None));
    }
}
