//! World information: what is known is taken over, what is foreign is not destroyed.

use std::path::PathBuf;

use rc_data::GameData;
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_server::level::Level;
use rc_world::storage::Records;

fn game() -> Option<&'static GameData> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
    if !path.exists() {
        eprintln!("skipped: {} is missing", path.display());
        return None;
    }
    Some(rc_data::init(&path).unwrap())
}

fn sample(data: &GameData) -> Records {
    let mut level = Level::new(-77, BlockPos::new(1, 80, -3), "flat:bedrock,3*stone;desert".into());
    (level.age, level.clock, level.difficulty, level.hardcore) = (500, 90_000, 3, true);
    (level.raining, level.weather_timer) = (true, 444);
    level.rules.set("keep_inventory", "true").unwrap();
    level.rules.set("random_tick_speed", "9").unwrap();
    level.save(data, "Sample", 1)
}

/// Adds something RustCraft does not know to the content of a file.
fn extend(file: &mut Compound, key: &str, value: Nbt) {
    let content = file.compound("data").cloned().unwrap().with(key, value);
    file.put("data", content);
}

#[test]
fn everything_known_survives() {
    let Some(data) = game() else { return };
    let level = Level::load(data, sample(data)).unwrap();
    assert_eq!((level.seed, level.age, level.clock, level.difficulty), (-77, 500, 90_000, 3));
    assert_eq!((level.raining, level.weather_timer, level.hardcore, level.foreign), (true, 444, true, false));
    assert_eq!((level.spawn, level.generator.as_str()), (BlockPos::new(1, 80, -3), "flat:bedrock,3*stone;desert"));
    assert!(level.rules.keep_inventory && level.rules.random_tick_speed == 9);
}

#[test]
fn worlds_of_the_game_keep_what_only_it_understands() {
    let Some(data) = game() else { return };
    let mut records = sample(data);
    records.level.0.retain(|(key, _)| key != "RustCraft");
    records.level.put("LevelName", "My world");
    records.level.put("singleplayer_uuid", vec![1, 2, 3, 4]);
    extend(&mut records.rules, "minecraft:spawn_phantoms", false.into());
    extend(&mut records.clocks, "minecraft:the_end", Compound::new().with("total_ticks", 5i64).into());

    let level = Level::load(data, records.clone()).unwrap();
    // Without our own note, the game's information gives away the flat world.
    assert!(level.foreign);
    assert_eq!(level.generator, "flat:1*minecraft:bedrock,3*minecraft:stone;minecraft:desert");
    let saved = level.save(data, "folder", 0);
    assert_eq!(saved.level.string("LevelName"), Some("My world"));
    assert_eq!(saved.level.get("singleplayer_uuid"), Some(&Nbt::IntArray(vec![1, 2, 3, 4])));
    assert_eq!(saved.level.int("GameType"), Some(1));
    assert_eq!(saved.rules.compound("data").unwrap().int("minecraft:spawn_phantoms"), Some(0));
    assert_eq!(saved.clocks, records.clocks);

    // If a file comes from an older version, only what is known from it counts.
    records.rules.put("DataVersion", data.data_version - 100);
    let saved = Level::load(data, records).unwrap().save(data, "folder", 0);
    let rules = saved.rules.compound("data").unwrap();
    assert_eq!((rules.int("minecraft:spawn_phantoms"), rules.int("minecraft:keep_inventory")), (None, Some(1)));
}

#[test]
fn unusable_worlds_are_refused() {
    let Some(data) = game() else { return };
    let mut newer = sample(data);
    newer.level.put("DataVersion", data.data_version + 1);
    assert!(Level::load(data, newer).is_err_and(|e| e.contains("newer version")));
    let mut broken = sample(data);
    broken.generator = Compound::new();
    assert!(Level::load(data, broken).is_err_and(|e| e.contains("world_gen_settings.dat")));
}
