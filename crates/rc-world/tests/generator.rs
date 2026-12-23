//! Gelaende: wiederholbar, an Chunkgrenzen nahtlos, brauchbarer Einstiegspunkt.

use std::collections::HashMap;
use std::path::PathBuf;

use rc_data::{GameData, state_flags};
use rc_world::chunk::{Chunk, ChunkPos, MAX_Y, MIN_Y};
use rc_world::generator::{Generator, SEA};

fn game() -> Option<&'static GameData> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
    if !path.exists() {
        eprintln!("uebersprungen: {} fehlt", path.display());
        return None;
    }
    Some(rc_data::init(&path).unwrap())
}

#[test]
fn same_seed_gives_same_world() {
    let Some(data) = game() else { return };
    let (a, b) = (Generator::terrain(data, 42).unwrap(), Generator::terrain(data, 42).unwrap());
    let other = Generator::terrain(data, 43).unwrap();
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

/// Fast jedes Laub muss ueber hoechstens sechs Schritte durch Laub einen Stamm erreichen,
/// auch wenn der Stamm im Nachbarchunk steht. Sonst waeren Baeume an Grenzen zerschnitten.
/// Einzelne Blaetter ohne Halt gibt es auch im Original, sie verwelken dann.
#[test]
fn trees_are_whole_across_chunk_borders() {
    let Some(data) = game() else { return };
    let (mut leaves, mut crossing, mut lost) = (0, 0, 0);
    for seed in [1, 7, 99] {
        let generator = Generator::terrain(data, seed).unwrap();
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
    assert!(lost * 50 < leaves, "{lost} von {leaves} Laub ohne Stamm");
    assert!(leaves > 500 && crossing > 20, "zu wenig geprueft: {leaves} Laub, {crossing} ueber Grenzen");
}

#[test]
fn spawn_is_dry_and_free() {
    let Some(data) = game() else { return };
    for seed in 0..25 {
        let generator = Generator::terrain(data, seed * 7919).unwrap();
        let spawn = generator.find_spawn();
        let chunk = generator.generate(data, ChunkPos::of(spawn));
        let (x, z) = (spawn.x & 15, spawn.z & 15);
        let ground = chunk.get(x, spawn.y - 1, z);
        assert!(data.has(ground, state_flags::MOTION_BLOCKING), "Startwert {seed}: Boden {}", data.block(ground).name);
        assert!(data.fluid[usize::from(ground)] == 0);
        assert!(spawn.y > SEA && spawn.y < 200);
    }
}

#[test]
fn world_has_bedrock_floor_and_open_sky() {
    let Some(data) = game() else { return };
    let generator = Generator::terrain(data, 5).unwrap();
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
    assert!(Generator::flat(data, "gibtsnicht").is_err());
    assert!(Generator::flat(data, "500*stone").is_err());
}
