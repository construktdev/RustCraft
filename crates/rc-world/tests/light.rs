//! Prueft die schrittweise Lichtberechnung gegen eine vollstaendige Neuberechnung.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use rc_data::{GameData, Rng};
use rc_protocol::BlockPos;
use rc_world::chunk::{Chunk, ChunkPos, MIN_Y};
use rc_world::light::{self, Region};

fn game() -> Option<&'static GameData> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
    if !path.exists() {
        eprintln!("uebersprungen: {} fehlt", path.display());
        return None;
    }
    Some(rc_data::init(&path).unwrap())
}

type World = HashMap<ChunkPos, Arc<Chunk>>;

fn area(world: &World, center: ChunkPos) -> [&Chunk; 9] {
    std::array::from_fn(|i| &*world[&center.offset(i as i32 % 3 - 1, i as i32 / 3 - 1)])
}

/// Huegeliger Boden mit Hoehlen, Wasser, Laub und Lichtquellen auf 7x7 Chunks.
fn build(data: &GameData, seed: u64) -> World {
    let mut rng = Rng::new(seed);
    let k = &data.known;
    let glow = data.block_id("glowstone").map(|b| data.blocks[usize::from(b)].default_state).unwrap();
    let mut world = World::new();
    for cx in -3..=3 {
        for cz in -3..=3 {
            let mut chunk = Chunk::empty(ChunkPos::new(cx, cz), 0);
            for i in 0..256 {
                let (x, z) = (i & 15, i >> 4);
                let height = MIN_Y + 20 + rng.below(9) as i32;
                for y in MIN_Y..height {
                    let state = match rng.below(100) {
                        0..45 => 0,
                        45..52 => k.water,
                        52..58 => k.oak_leaves,
                        58 => glow,
                        59 => k.lava,
                        _ => k.stone,
                    };
                    chunk.set(data, x, y, z, state);
                }
            }
            world.insert(chunk.pos, Arc::new(chunk));
        }
    }
    let lit: Vec<_> = (-2..=2)
        .flat_map(|x| (-2..=2).map(move |z| ChunkPos::new(x, z)))
        .map(|pos| (pos, light::light_chunk(data, area(&world, pos))))
        .collect();
    for (pos, light) in lit {
        Arc::make_mut(world.get_mut(&pos).unwrap()).light = light;
    }
    world
}

#[test]
fn incremental_updates_match_full_recomputation() {
    let Some(data) = game() else { return };
    let k = &data.known;
    let glow = data.parse_state("glowstone").unwrap();
    let palette = [0, 0, k.stone, k.water, k.oak_leaves, glow, k.lava, data.parse_state("torch").unwrap()];
    for seed in 0..4u64 {
        let mut world = build(data, seed);
        let mut rng = Rng::new(seed + 100);
        for round in 0..30 {
            // Mal einzelne, mal viele Aenderungen auf einmal
            let count = if round % 3 == 0 { 60 } else { 1 };
            let mut changes = Vec::new();
            for _ in 0..count {
                let pos = BlockPos::new(rng.below(16) as i32, MIN_Y + rng.below(40) as i32, rng.below(16) as i32);
                let state = palette[rng.below(palette.len() as u32) as usize];
                let chunk = world.get_mut(&ChunkPos::of(pos)).unwrap();
                Arc::make_mut(chunk).set(data, pos.x, pos.y, pos.z, state);
                changes.push(pos);
            }
            let center = ChunkPos::new(0, 0);
            let mut slots: HashMap<ChunkPos, &mut Arc<Chunk>> = world.iter_mut().map(|(k, v)| (*k, v)).collect();
            let chunks = std::array::from_fn(|i| slots.remove(&center.offset(i as i32 % 3 - 1, i as i32 / 3 - 1)));
            light::update(data, &mut Region { center, chunks, touched: 0 }, &changes);

            for (dx, dz) in (-1..=1).flat_map(|x| (-1..=1).map(move |z| (x, z))) {
                let pos = center.offset(dx, dz);
                let expected = light::light_chunk(data, area(&world, pos));
                let chunk = &world[&pos];
                for y in MIN_Y..MIN_Y + 60 {
                    for i in 0..256 {
                        let (x, z) = (i & 15, i >> 4);
                        let section = ((y - MIN_Y) >> 4) as usize + 1;
                        let index = rc_world::chunk::index(x, y, z);
                        let at = format!("seed {seed} Runde {round} Chunk {dx},{dz} Feld {x},{y},{z}");
                        assert_eq!(chunk.sky_light(x, y, z), expected.sky[section].get(index), "Himmel {at}");
                        assert_eq!(chunk.block_light(x, y, z), expected.block[section].get(index), "Block {at}");
                    }
                }
            }
        }
    }
}

#[test]
fn open_sky_and_single_lamp_have_known_values() {
    let Some(data) = game() else { return };
    let mut world: World = (-1..=1)
        .flat_map(|x| (-1..=1).map(move |z| ChunkPos::new(x, z)))
        .map(|pos| (pos, Arc::new(Chunk::empty(pos, 0))))
        .collect();
    // Geschlossene Steinplatte in y = 100, darunter eine Lampe
    for chunk in world.values_mut() {
        for i in 0..256 {
            Arc::make_mut(chunk).set(data, i & 15, 100, i >> 4, data.known.stone);
        }
    }
    let lamp = data.parse_state("glowstone").unwrap();
    Arc::make_mut(world.get_mut(&ChunkPos::new(0, 0)).unwrap()).set(data, 8, 50, 8, lamp);
    let light = light::light_chunk(data, area(&world, ChunkPos::new(0, 0)));
    let sky = |x: i32, y: i32, z: i32| light.sky[((y - MIN_Y) >> 4) as usize + 1].get(rc_world::chunk::index(x, y, z));
    let block =
        |x: i32, y: i32, z: i32| light.block[((y - MIN_Y) >> 4) as usize + 1].get(rc_world::chunk::index(x, y, z));
    assert_eq!((sky(3, 101, 3), sky(3, 100, 3), sky(3, 99, 3)), (15, 0, 0));
    assert_eq!((block(8, 50, 8), block(8, 51, 8), block(0, 50, 8), block(15, 57, 8)), (15, 14, 7, 1));
    assert_eq!(block(8, 65, 8), 0);
}
