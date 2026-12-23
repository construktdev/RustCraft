//! Terrain: repeatable, seamless at chunk borders, usable spawn point.

use std::collections::HashMap;
use std::path::PathBuf;

use rc_data::{GameData, state_flags};
use rc_protocol::Nbt;
use rc_world::chunk::{Chunk, ChunkPos, LOOSE, MAX_Y, MIN_Y, ZONES};
use rc_world::generator::{Generator, SEA};

fn game() -> Option<&'static GameData> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
    if !path.exists() {
        eprintln!("skipped: {} is missing", path.display());
        return None;
    }
    Some(rc_data::init(&path).unwrap())
}

#[test]
fn same_seed_gives_same_world() {
    let Some(data) = game() else { return };
    let (a, b) = (Generator::terrain(data, 42, true).unwrap(), Generator::terrain(data, 42, true).unwrap());
    let other = Generator::terrain(data, 43, true).unwrap();
    let mut differs = false;
    for i in 0..12 {
        let pos = ChunkPos::new(i * 37 - 200, i * -53);
        let (x, y, z) = (a.generate(data, pos), b.generate(data, pos), other.generate(data, pos));
        for y0 in (MIN_Y..200).step_by(3) {
            for j in 0..256 {
                assert_eq!(x.get(j & 15, y0, j >> 4), y.get(j & 15, y0, j >> 4));
                differs |= x.get(j & 15, y0, j >> 4) != z.get(j & 15, y0, j >> 4);
            }
        }
    }
    assert!(differs);
}

/// Almost every leaf must reach a trunk through at most six steps of leaves, even if the trunk is
/// in the neighboring chunk. Otherwise trees would be cut off at borders. Single leaves without
/// support also exist in the original, they decay then.
#[test]
fn trees_are_whole_across_chunk_borders() {
    let Some(data) = game() else { return };
    let (mut leaves, mut crossing, mut lost) = (0, 0, 0);
    for seed in [1, 7, 99] {
        let generator = Generator::terrain(data, seed, true).unwrap();
        let spawn = ChunkPos::of(generator.find_spawn());
        let chunks: HashMap<ChunkPos, Chunk> = (-6..=6)
            .flat_map(|x| (-6..=6).map(move |z| spawn.offset(x, z)))
            .map(|pos| (pos, generator.generate(data, pos)))
            .collect();
        let get =
            |x: i32, y: i32, z: i32| chunks.get(&ChunkPos::new(x >> 4, z >> 4)).map_or(0, |c| c.get(x & 15, y, z & 15));
        let is = |state: u16, end: &str| data.block(state).short_name().ends_with(end);
        for cx in -5..=5 {
            for cz in -5..=5 {
                let pos = spawn.offset(cx, cz);
                for y in SEA..180 {
                    for i in 0..256 {
                        let start = (pos.x * 16 + (i & 15), y, pos.z * 16 + (i >> 4));
                        if !is(get(start.0, y, start.2), "leaves") {
                            continue;
                        }
                        leaves += 1;
                        let mut seen = vec![start];
                        let mut front = vec![start];
                        let mut found = None;
                        for _ in 0..6 {
                            let mut next = Vec::new();
                            for (x, y, z) in front.drain(..) {
                                for (dx, dy, dz) in
                                    [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, -1, 0), (0, 0, 1), (0, 0, -1)]
                                {
                                    let at = (x + dx, y + dy, z + dz);
                                    let state = get(at.0, at.1, at.2);
                                    if is(state, "_log") {
                                        found.get_or_insert(at);
                                    } else if is(state, "leaves") && !seen.contains(&at) {
                                        seen.push(at);
                                        next.push(at);
                                    }
                                }
                            }
                            if found.is_some() {
                                break;
                            }
                            front = next;
                        }
                        match found {
                            Some(log) => crossing += i32::from((log.0 >> 4, log.2 >> 4) != (pos.x, pos.z)),
                            None => lost += 1,
                        }
                    }
                }
            }
        }
    }
    assert!(lost * 50 < leaves, "{lost} of {leaves} leaves without a trunk");
    assert!(leaves > 500 && crossing > 20, "too little checked: {leaves} leaves, {crossing} across borders");
}

#[test]
fn spawn_is_dry_and_free() {
    let Some(data) = game() else { return };
    for seed in 0..25 {
        let generator = Generator::terrain(data, seed * 7919, true).unwrap();
        let spawn = generator.find_spawn();
        let chunk = generator.generate(data, ChunkPos::of(spawn));
        let (x, z) = (spawn.x & 15, spawn.z & 15);
        let ground = chunk.get(x, spawn.y - 1, z);
        assert!(data.has(ground, state_flags::MOTION_BLOCKING), "Seed {seed}: ground {}", data.block(ground).name);
        assert!(data.fluid[usize::from(ground)] == 0);
        assert!(spawn.y > SEA && spawn.y < 200);
    }
}

#[test]
fn world_has_bedrock_floor_and_open_sky() {
    let Some(data) = game() else { return };
    let generator = Generator::terrain(data, 5, true).unwrap();
    for i in 0..40 {
        let chunk = generator.generate(data, ChunkPos::new(i * 61, i * -29));
        for j in 0..256 {
            assert_eq!(chunk.get(j & 15, MIN_Y, j >> 4), data.known.bedrock);
            assert_eq!(chunk.get(j & 15, MAX_Y - 1, j >> 4), 0);
        }
    }
}

#[test]
fn flat_layers_are_parsed() {
    let Some(data) = game() else { return };
    let flat = Generator::flat(data, "minecraft:bedrock, 2*minecraft:dirt,grass_block").unwrap();
    let chunk = flat.generate(data, ChunkPos::new(3, 3));
    let column: Vec<u16> = (0..5).map(|y| chunk.get(4, MIN_Y + y, 9)).collect();
    let k = &data.known;
    assert_eq!(column, [k.bedrock, k.dirt, k.dirt, k.grass_block, 0]);
    assert_eq!(flat.find_spawn().y, MIN_Y + 4);
    assert!(Generator::flat(data, "missing").is_err());
    assert!(Generator::flat(data, "500*stone").is_err());
}

/// IDs of all entries under a key, in the chunks around this one
fn listed(generator: &Generator, data: &GameData, center: ChunkPos, key: &str) -> Vec<String> {
    let around = (-4..=4).flat_map(|x| (-4..=4).map(move |z| center.offset(x, z)));
    let extras = around.filter_map(|pos| generator.generate(data, pos).extra);
    let read = |extra: &rc_protocol::Compound| -> Vec<String> {
        let list = extra.list(key).unwrap_or_default().iter().filter_map(Nbt::as_compound);
        list.filter_map(|entry| entry.string("id").map(str::to_owned)).collect()
    };
    extras.flat_map(|extra| read(&extra)).collect()
}

/// Seed 42 has a village and an ocean monument there in the game.
#[test]
fn structures_bring_their_residents() {
    let Some(data) = game() else { return };
    let (village, monument) = (ChunkPos::new(-185, 5), ChunkPos::new(49, -11));
    let generator = Generator::terrain(data, 42, true).unwrap();
    let residents = listed(&generator, data, village, LOOSE);
    assert!(residents.iter().filter(|id| *id == "minecraft:villager").count() > 2, "{residents:?}");
    let elders = listed(&generator, data, monument, LOOSE);
    assert_eq!(elders.iter().filter(|id| *id == "minecraft:elder_guardian").count(), 3, "{elders:?}");
    assert!(listed(&generator, data, monument, ZONES).iter().any(|id| id.ends_with("monument")));

    let bare = Generator::terrain(data, 42, false).unwrap();
    assert!(listed(&bare, data, village, LOOSE).is_empty());
    assert!(listed(&bare, data, monument, ZONES).is_empty());
}

/// Mineshafts leave chests on wheels behind, also below villages.
#[test]
fn structures_bring_their_furniture() {
    let Some(data) = game() else { return };
    let generator = Generator::terrain(data, 42, true).unwrap();
    let extra = generator.generate(data, ChunkPos::new(25, 66)).extra.unwrap();
    let mut carts = extra.list(LOOSE).unwrap_or_default().iter().filter_map(Nbt::as_compound);
    let cart = carts.find(|e| e.string("id") == Some("minecraft:chest_minecart")).expect("cart");
    assert_eq!(cart.string("LootTable"), Some("minecraft:chests/abandoned_mineshaft"));
    let furniture = listed(&generator, data, ChunkPos::new(-185, 5), LOOSE);
    assert!(furniture.iter().any(|id| id == "minecraft:chest_minecart"), "{furniture:?}");
}
