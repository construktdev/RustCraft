//! State of the world as a whole: time, weather, spawn point and game rules.

use rc_data::{GameData, Rng, short};
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::storage::Records;

macro_rules! rules {
    ($($(#[$doc:meta])* $name:ident: $ty:ty = $default:expr,)*) => {
        #[derive(Clone, Debug)]
        pub struct Rules { $($(#[$doc])* pub $name: $ty,)* }

        impl Default for Rules {
            fn default() -> Self {
                Self { $($name: $default,)* }
            }
        }

        impl Rules {
            pub const NAMES: &[&str] = &[$(stringify!($name),)*];

            pub fn get(&self, name: &str) -> Option<String> {
                match name {
                    $(stringify!($name) => Some(self.$name.to_string()),)*
                    _ => None,
                }
            }

            pub fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
                match name {
                    $(stringify!($name) => {
                        self.$name = value.parse().map_err(|_| format!("`{value}` is not a valid value for {name}"))?;
                    })*
                    _ => return Err(format!("Unknown game rule `{name}`")),
                }
                Ok(())
            }
        }
    };
}

rules! {
    advance_time: bool = true,
    advance_weather: bool = true,
    /// Only counts if `enable-command-block` is on as well
    command_blocks_work: bool = true,
    /// Whether operators read along what command blocks answer
    command_block_output: bool = true,
    max_command_sequence_length: u32 = 65_536,
    /// `/execute` may split up into this many branches.
    max_command_forks: u32 = 65_536,
    keep_inventory: bool = false,
    immediate_respawn: bool = false,
    natural_health_regeneration: bool = true,
    fall_damage: bool = true,
    drowning_damage: bool = true,
    fire_damage: bool = true,
    pvp: bool = true,
    tnt_explodes: bool = true,
    show_death_messages: bool = true,
    /// Share of sleeping players at which the night ends
    players_sleeping_percentage: u32 = 100,
    random_tick_speed: u32 = 3,
    spawn_mobs: bool = true,
    spawner_blocks_work: bool = true,
    spawn_monsters: bool = true,
    /// Whether creatures leave loot and experience
    mob_drops: bool = true,
    /// Whether creatures change blocks, for example through explosions
    mob_griefing: bool = true,
    /// Fire only spreads this close to a player, 0 stops it and -1 lifts the limit
    fire_spread_radius_around_player: i32 = 128,
    raids: bool = true,
    /// Ticks one has to stand in a portal
    players_nether_portal_default_delay: i32 = 80,
    players_nether_portal_creative_delay: i32 = 0,
    spawn_patrols: bool = true,
    spawn_wandering_traders: bool = true,
}

impl Rules {
    /// Translates the former names such as `keepInventory` into today's.
    pub fn canonical(name: &str) -> String {
        let name = short(name);
        match name {
            "commandBlocksEnabled" => "command_blocks_work",
            "maxCommandForkCount" => "max_command_forks",
            "maxCommandChainLength" => "max_command_sequence_length",
            "doDaylightCycle" => "advance_time",
            "doWeatherCycle" => "advance_weather",
            "naturalRegeneration" => "natural_health_regeneration",
            "doImmediateRespawn" => "immediate_respawn",
            "doMobSpawning" => "spawn_mobs",
            "spawnerBlocksWork" => "spawner_blocks_work",
            "doMobLoot" => "mob_drops",
            "doPatrolSpawning" => "spawn_patrols",
            "doTraderSpawning" => "spawn_wandering_traders",
            _ => {
                let mut out = String::with_capacity(name.len() + 4);
                for c in name.chars() {
                    if c.is_ascii_uppercase() {
                        out.push('_');
                    }
                    out.push(c.to_ascii_lowercase());
                }
                return out;
            }
        }
        .into()
    }

    /// Reads the entries from `game_rules.dat`. Rules RustCraft does not know are skipped.
    fn read(&mut self, saved: &Compound) {
        for (name, value) in &saved.0 {
            let text = match value {
                Nbt::Byte(on) => (*on != 0).to_string(),
                value => value.as_i64().unwrap_or_default().to_string(),
            };
            let _ = self.set(short(name), &text);
        }
    }

    fn write(&self, out: &mut Compound) {
        for name in Self::NAMES {
            let text = self.get(name).unwrap_or_default();
            let value = match text.parse::<bool>() {
                Ok(on) => Nbt::from(on),
                Err(_) => Nbt::from(text.parse().unwrap_or(i32::MAX)),
            };
            out.put(&format!("minecraft:{name}"), value);
        }
    }
}

pub const DAY: i64 = 24_000;
const OVERWORLD: &str = "minecraft:overworld";
/// Flat world without specifications of its own
pub const DEFAULT_LAYERS: &str = "bedrock,2*dirt,grass_block";

pub struct Level {
    pub seed: i64,
    /// Age of the world in ticks
    pub age: i64,
    /// State of the day clock, keeps running across days
    pub clock: i64,
    pub raining: bool,
    pub thundering: bool,
    pub rain: f32,
    pub thunder: f32,
    pub weather_timer: i32,
    pub spawn: BlockPos,
    pub spawn_yaw: f32,
    /// 0 peaceful to 3 hard
    pub difficulty: i32,
    pub hardcore: bool,
    pub rules: Rules,
    /// `terrain` or `flat:<layers>`
    pub generator: String,
    /// Do villages, mines and other structures appear in new chunks?
    pub structures: bool,
    /// The world was created by another program.
    pub foreign: bool,
    /// State of raids, patrols and traders when loading
    pub saga: Compound,
    /// State of the fight against the dragon
    pub lair: Compound,
    /// Portal blocks per dimension when loading
    pub portals: Compound,
    /// Scoreboard when loading
    pub board: Compound,
    /// The state when loading. What RustCraft does not know of it, it writes back unchanged.
    kept: Records,
}

pub const DIFFICULTIES: [&str; 4] = ["peaceful", "easy", "normal", "hard"];

pub fn parse_difficulty(text: &str) -> Option<i32> {
    let index = DIFFICULTIES.iter().position(|d| *d == text).or_else(|| text.parse().ok())?;
    (index < 4).then_some(index as i32)
}

/// Layers of a flat world in the notation of [`rc_world::generator::Generator::flat`]. `None` if
/// the Overworld has terrain.
fn flat_layers(settings: &Compound) -> Option<String> {
    let generator = settings.compound("dimensions")?.compound(OVERWORLD)?.compound("generator")?;
    if short(generator.string("type")?) != "flat" {
        return None;
    }
    let settings = generator.compound("settings")?;
    let layers = settings.list("layers")?.iter().filter_map(Nbt::as_compound);
    let layers: Vec<String> =
        layers.map(|l| format!("{}*{}", l.int("height").unwrap_or(1), l.string("block").unwrap_or("air"))).collect();
    Some(format!("{};{}", layers.join(","), settings.string("biome").unwrap_or("plains")))
}

/// Describes the dimensions in such a way that the game itself can open the world too.
fn generator_settings(generator: &str, seed: i64, structures: bool) -> Compound {
    let noise = |settings: &str, source: Compound| {
        Compound::new().with("type", "minecraft:noise").with("settings", settings).with("biome_source", source)
    };
    let preset = |name: &str| Compound::new().with("type", "minecraft:multi_noise").with("preset", name);
    let overworld = match generator.strip_prefix("flat:") {
        None => noise(OVERWORLD, preset(OVERWORLD)),
        Some(flat) => {
            let flat = if flat.is_empty() { DEFAULT_LAYERS } else { flat };
            let (layers, biome) = flat.split_once(';').unwrap_or((flat, "plains"));
            let layers = layers.split(',').filter(|part| !part.trim().is_empty()).map(|part| {
                let (height, block) = part.split_once('*').unwrap_or(("1", part));
                let height = height.trim().parse().unwrap_or(1i32);
                Nbt::from(
                    Compound::new().with("height", height).with("block", format!("minecraft:{}", short(block.trim()))),
                )
            });
            let settings = Compound::new()
                .with("layers", layers.collect::<Vec<_>>())
                .with("biome", format!("minecraft:{}", short(biome.trim())))
                .with("features", false)
                .with("lakes", false)
                .with("structure_overrides", Vec::<Nbt>::new());
            Compound::new().with("type", "minecraft:flat").with("settings", settings)
        }
    };
    let dimension = |name: &str, generator: Compound| Compound::new().with("type", name).with("generator", generator);
    let (nether, end) = ("minecraft:the_nether", "minecraft:the_end");
    let dimensions = Compound::new()
        .with(OVERWORLD, dimension(OVERWORLD, overworld))
        .with(nether, dimension(nether, noise("minecraft:nether", preset("minecraft:nether"))))
        .with(end, dimension(end, noise("minecraft:end", Compound::new().with("type", end))));
    Compound::new()
        .with("seed", seed)
        .with("generate_structures", structures)
        .with("bonus_chest", false)
        .with("dimensions", dimensions)
}

impl Level {
    pub fn new(seed: i64, spawn: BlockPos, generator: String) -> Self {
        Self {
            seed,
            age: 0,
            clock: 1000,
            raining: false,
            thundering: false,
            rain: 0.0,
            thunder: 0.0,
            weather_timer: 24_000,
            spawn,
            spawn_yaw: 0.0,
            difficulty: 1,
            hardcore: false,
            rules: Rules::default(),
            generator,
            structures: true,
            foreign: false,
            saga: Compound::new(),
            lair: Compound::new(),
            portals: Compound::new(),
            board: Compound::new(),
            kept: Records::default(),
        }
    }

    /// Takes over a saved world, including one that the game itself created.
    pub fn load(data: &GameData, records: Records) -> Result<Self, String> {
        let version = i64::from(data.data_version);
        let mut kept = records;
        let level = &kept.level;
        if level.int("DataVersion").is_some_and(|v| v > version) {
            let name = level.compound("Version").and_then(|v| v.string("Name")).unwrap_or("unknown");
            return Err(format!("The world comes from the newer version {name} and is therefore left untouched"));
        }
        fn body(file: &Compound) -> Option<&Compound> {
            file.compound("data")
        }
        let settings = body(&kept.generator).ok_or("data/minecraft/world_gen_settings.dat is missing")?;
        let own = level.compound("RustCraft").and_then(|own| own.string("generator"));
        let generator = own.map(str::to_owned).unwrap_or_else(|| match flat_layers(settings) {
            Some(layers) => format!("flat:{layers}"),
            None => "terrain".into(),
        });
        let spawn = level.compound("spawn");
        let place = spawn.and_then(|s| match s.get("pos") {
            Some(Nbt::IntArray(pos)) if pos.len() == 3 => Some(BlockPos::new(pos[0], pos[1], pos[2])),
            _ => None,
        });
        let mut rules = Rules::default();
        body(&kept.rules).into_iter().for_each(|saved| rules.read(saved));
        let weather = |key: &str| body(&kept.weather).and_then(|w| w.int(key)).unwrap_or(0);
        let timer = if weather("clear_weather_time") > 0 { "clear_weather_time" } else { "rain_time" };
        let clock = body(&kept.clocks).and_then(|c| c.compound(OVERWORLD)?.int("total_ticks"));
        let difficulty = level.compound("difficulty_settings");
        let mut out = Self {
            seed: settings.int("seed").ok_or("The seed is missing from data/minecraft/world_gen_settings.dat")?,
            age: level.int("Time").unwrap_or(0),
            clock: clock.unwrap_or(0),
            raining: weather("raining") != 0,
            thundering: weather("thundering") != 0,
            rain: 0.0,
            thunder: 0.0,
            weather_timer: weather(timer).clamp(1, 1_000_000_000) as i32,
            spawn: place.ok_or("The spawn point is missing from level.dat")?,
            spawn_yaw: spawn.and_then(|s| s.double("yaw")).unwrap_or(0.0) as f32,
            difficulty: difficulty.and_then(|d| parse_difficulty(d.string("difficulty")?)).unwrap_or(2),
            hardcore: difficulty.and_then(|d| d.int("hardcore")) == Some(1),
            rules,
            generator,
            structures: settings.int("generate_structures") != Some(0),
            foreign: own.is_none(),
            saga: level.compound("RustCraft").and_then(|own| own.compound("saga")).cloned().unwrap_or_default(),
            lair: level.compound("RustCraft").and_then(|own| own.compound("dragon")).cloned().unwrap_or_default(),
            portals: level.compound("RustCraft").and_then(|own| own.compound("portals")).cloned().unwrap_or_default(),
            board: body(&kept.scoreboard).cloned().unwrap_or_default(),
            kept: Records::default(),
        };
        // From older versions only what is known: on saving everything counts as current, and the
        // game would no longer convert outdated parts of it.
        for file in [&mut kept.level, &mut kept.rules, &mut kept.weather, &mut kept.clocks] {
            if file.int("DataVersion") != Some(version) {
                *file = Compound::new();
            }
        }
        out.kept = kept;
        Ok(out)
    }

    pub fn save(&self, data: &GameData, name: &str, mode: i32) -> Records {
        let mut out = self.kept.clone();
        let file = |content: Compound| Compound::new().with("DataVersion", data.data_version).with("data", content);
        let body = |file: &Compound| file.compound("data").cloned().unwrap_or_default();

        let mut rules = body(&out.rules);
        self.rules.write(&mut rules);
        out.rules = file(rules);
        out.weather = file(
            body(&out.weather)
                .with("raining", self.raining)
                .with("thundering", self.thundering)
                .with("clear_weather_time", 0)
                .with("rain_time", self.weather_timer)
                .with("thunder_time", self.weather_timer),
        );
        let clocks = body(&out.clocks);
        let clock = clocks
            .compound(OVERWORLD)
            .cloned()
            .unwrap_or_else(|| Compound::new().with("partial_tick", 0.0f32).with("rate", 1.0f32).with("paused", false));
        out.clocks = file(clocks.with(OVERWORLD, clock.with("total_ticks", self.clock)));
        out.generator = file(generator_settings(&self.generator, self.seed, self.structures));

        let level = &mut out.level;
        let version = Nbt::from(data.data_version);
        let mut history = level.list("version_history").unwrap_or_default().to_vec();
        if history.last() != Some(&version) {
            history.push(version);
        }
        let mut brands = level.list("ServerBrands").unwrap_or_default().to_vec();
        if !brands.contains(&"RustCraft".into()) {
            brands.push("RustCraft".into());
        }
        let locked = level.compound("difficulty_settings").and_then(|d| d.int("locked")) == Some(1);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        for (key, value) in [("LevelName", Nbt::from(name)), ("GameType", mode.into()), ("allowCommands", false.into())]
        {
            if level.get(key).is_none() {
                level.put(key, value);
            }
        }
        level.put("DataVersion", data.data_version);
        level.put("version", 19133);
        level.put("version_history", history);
        level.put("ServerBrands", brands);
        level.put("WasModded", true);
        level.put("initialized", true);
        level.put("LastPlayed", now as i64);
        level.put("Time", self.age);
        let version = Compound::new()
            .with("Id", data.data_version)
            .with("Name", data.version.as_str())
            .with("Series", "main")
            .with("Snapshot", false);
        level.put("Version", version);
        let difficulty = Compound::new()
            .with("difficulty", DIFFICULTIES[self.difficulty.clamp(0, 3) as usize])
            .with("hardcore", self.hardcore)
            .with("locked", locked);
        level.put("difficulty_settings", difficulty);
        let pos = Nbt::IntArray(vec![self.spawn.x, self.spawn.y, self.spawn.z]);
        let spawn = Compound::new()
            .with("dimension", OVERWORLD)
            .with("pos", pos)
            .with("yaw", self.spawn_yaw)
            .with("pitch", 0.0f32);
        level.put("spawn", spawn);
        level.put("RustCraft", Compound::new().with("generator", self.generator.as_str()));
        out
    }

    /// Names of the data packs that are switched on and off
    pub fn packs(&self) -> (Vec<String>, Vec<String>) {
        let packs = self.kept.level.compound("DataPacks");
        let names = |key: &str| {
            let list = packs.and_then(|packs| packs.list(key)).unwrap_or_default();
            list.iter().filter_map(|name| name.as_str().map(str::to_owned)).collect()
        };
        (names("Enabled"), names("Disabled"))
    }

    pub fn is_day(&self) -> bool {
        self.clock.rem_euclid(DAY) < 12_542 || self.clock.rem_euclid(DAY) >= 23_460
    }

    /// Advances time and weather. `true` if the weather visibly changes.
    pub fn advance(&mut self, rng: &mut Rng) -> bool {
        self.age += 1;
        if self.rules.advance_time {
            self.clock += 1;
        }
        if self.rules.advance_weather {
            self.weather_timer -= 1;
            if self.weather_timer <= 0 {
                self.raining = !self.raining;
                self.thundering = self.raining && rng.below(4) == 0;
                self.weather_timer =
                    if self.raining { 12_000 + rng.below(12_000) } else { 12_000 + rng.below(168_000) } as i32;
            }
        }
        let fade = |value: &mut f32, on: bool| {
            let next = (*value + if on { 0.01 } else { -0.01 }).clamp(0.0, 1.0);
            std::mem::replace(value, next) != next
        };
        let rain = fade(&mut self.rain, self.raining);
        fade(&mut self.thunder, self.raining && self.thundering) || rain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_round_trip_by_name() {
        let mut rules = Rules::default();
        rules.set("keep_inventory", "true").unwrap();
        rules.set("random_tick_speed", "30").unwrap();
        assert!(rules.keep_inventory && rules.get("random_tick_speed").as_deref() == Some("30"));
        assert!(rules.set("pvp", "maybe").is_err() && rules.set("not_a_rule", "1").is_err());
        assert!(Rules::NAMES.iter().all(|n| rules.get(n).is_some() && Rules::canonical(n) == *n));
        assert_eq!(Rules::canonical("playersSleepingPercentage"), "players_sleeping_percentage");
    }
}
