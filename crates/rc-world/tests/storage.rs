//! Saving and loading: contents stay the same, damage destroys nothing.

use std::fs;
use std::path::{Path, PathBuf};

use rc_data::{GameData, Rng};
use rc_protocol::{BlockPos, Compound, Reader, Uuid};
use rc_world::Dim;
use rc_world::chunk::{BlockEntity, Chunk, ChunkPos, MIN_Y, Sign};
use rc_world::item::ItemStack;
use rc_world::region::Regions;
use rc_world::storage::{Loaded, Records, Storage};

fn game() -> Option<&'static GameData> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
    if !path.exists() {
        eprintln!("skipped: {} is missing", path.display());
        return None;
    }
    Some(rc_data::init(&path).unwrap())
}

/// A folder of its own per test, removed at the end.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("rustcraft-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl std::ops::Deref for Dir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sample(data: &GameData, pos: ChunkPos, variety: u32, seed: u64) -> Chunk {
    let mut rng = Rng::new(seed);
    let mut chunk = Chunk::empty(pos, 3);
    for i in 0..4096 {
        let state = rng.below(variety) as u16;
        chunk.set(data, i & 15, MIN_Y + (i >> 8), i >> 4 & 15, state);
        chunk.set(data, i & 15, 70, i >> 4 & 15, data.known.grass_block);
    }
    chunk
}

fn assert_same(a: &Chunk, b: &Chunk) {
    for y in MIN_Y..MIN_Y + 150 {
        for i in 0..256 {
            let (x, z) = (i & 15, i >> 4);
            assert_eq!(a.get(x, y, z), b.get(x, y, z), "{x},{y},{z}");
            assert_eq!(a.biome(x, y, z), b.biome(x, y, z));
        }
    }
    assert_eq!(a.heights.surface, b.heights.surface);
    assert_eq!(a.heights.motion, b.heights.motion);
    let count = |c: &Chunk| -> Vec<_> { c.sections.iter().map(|s| (s.non_air, s.fluids, s.ticking)).collect() };
    assert_eq!(count(a), count(b));
}

/// The Nether has a folder of its own, 16 sections from 0 on and no sky.
#[test]
fn nether_chunks_are_kept_apart() {
    let Some(data) = game() else { return };
    let dir = Dir::new("nether");
    let storage = Storage::open(&dir).unwrap();
    let pos = ChunkPos::new(-3, 5);
    let mut chunk = Chunk::empty(pos, 3).within(Dim::Nether);
    let netherrack = data.parse_state("netherrack").unwrap();
    (0..256).for_each(|i| _ = chunk.set(data, i & 15, 0, i >> 4, netherrack));
    chunk.set(data, 4, 255, 4, data.known.stone);
    storage.save_chunk(data, &chunk, 0).unwrap();
    assert!(dir.join("dimensions/minecraft/the_nether/region/r.-1.0.mca").is_file());
    assert!(matches!(storage.load_chunk(data, Dim::Overworld, pos), Loaded::Missing));
    let Loaded::Chunk(back, ..) = storage.load_chunk(data, Dim::Nether, pos) else { panic!("not loaded") };
    assert_eq!((back.dim, back.get(0, 0, 0), back.get(4, 255, 4)), (Dim::Nether, netherrack, data.known.stone));
    assert_eq!(back.heights.surface, chunk.heights.surface);
    assert_eq!((back.sky_light(0, 200, 0), back.sky_light(0, 300, 0)), (0, 0));

    // On the wire: height maps from 0 on, then exactly 16 sections
    let mut out = Vec::new();
    rc_world::chunk::encode_chunk(data, &back, [None; 4], None, 64, &mut out);
    let mut r = Reader::new(&out);
    (r.varint().unwrap(), r.i32().unwrap(), r.i32().unwrap());
    for _ in 0..r.varint().unwrap() {
        r.varint().unwrap();
        let first = (0..r.varint().unwrap()).map(|_| r.i64().unwrap()).collect::<Vec<_>>()[0];
        assert_eq!(first & 511, 1);
    }
    let size = r.varint().unwrap() as usize;
    let body = &r.rest()[..size];
    let mut r = Reader::new(body);
    for i in 0..16 {
        let count = r.u16().unwrap();
        assert_eq!(count, [256, 0, 1][(i > 0) as usize + (i == 15) as usize], "section {i}");
        let fluids = r.u16().unwrap();
        assert_eq!(fluids, 0);
        for entries in [4096, 64] {
            let bits = r.u8().unwrap();
            if bits == 0 {
                r.varint().unwrap();
                continue;
            }
            (0..r.varint().unwrap()).for_each(|_| _ = r.varint().unwrap());
            (0..entries / (64 / usize::from(bits))).for_each(|_| _ = r.i64().unwrap());
        }
    }
    assert!(r.rest().is_empty());
}

#[test]
fn chunks_survive_a_round_trip() {
    let Some(data) = game() else { return };
    let dir = Dir::new("chunks");
    let mut chunks = Vec::new();
    {
        let storage = Storage::open(&dir).unwrap();
        // Negative coordinates, small, full and huge palettes
        for (i, variety) in [2u32, 16, 17, 256, 300, 3000].into_iter().enumerate() {
            let mut chunk = sample(data, ChunkPos::new(i as i32 - 3, -40 + i as i32), variety, i as u64);
            let at = BlockPos::new(chunk.pos.x * 16 + 5, 80, chunk.pos.z * 16 + 6);
            chunk.set(data, at.x, at.y, at.z, data.parse_state("chest[facing=west]").unwrap());
            let mut sword = ItemStack::new(data.item_id("diamond_sword").unwrap(), 1);
            sword.set_damage(17);
            sword.enchant(data.registry_id("minecraft:enchantment", "minecraft:sharpness").unwrap(), 4);
            let mut items = vec![ItemStack::EMPTY; 27];
            items[13] = sword;
            items[26] = ItemStack::new(data.item_id("dirt").unwrap(), 64);
            chunk.block_entities.insert(Chunk::entity_key(at), BlockEntity::Container(items));
            let sign = BlockPos::new(at.x, 81, at.z);
            chunk.set(data, sign.x, sign.y, sign.z, data.parse_state("oak_sign[rotation=4]").unwrap());
            let text =
                Sign { front: ["Hello".into(), "Wörld ☃".into(), String::new(), "😀".into()], ..Sign::default() };
            chunk.block_entities.insert(Chunk::entity_key(sign), BlockEntity::Sign(Box::new(text)));
            storage.save_chunk(data, &chunk, 1234).unwrap();
            chunks.push(chunk);
        }
        storage.sync().unwrap();
    }
    let storage = Storage::open(&dir).unwrap();
    for chunk in &chunks {
        let Loaded::Chunk(loaded) = storage.load_chunk(data, rc_world::Dim::Overworld, chunk.pos) else {
            panic!("not loaded")
        };
        assert_same(chunk, &loaded);
        let at = BlockPos::new(chunk.pos.x * 16 + 5, 80, chunk.pos.z * 16 + 6);
        let Some(BlockEntity::Container(items)) = loaded.block_entities.get(&Chunk::entity_key(at)) else {
            panic!("Chest is missing")
        };
        assert_eq!((items[13].damage(), items[13].enchantments()), (17, vec![("minecraft:sharpness", 4)]));
        assert_eq!(items[26].count, 64);
        let Some(BlockEntity::Sign(sign)) = loaded.block_entities.get(&Chunk::entity_key(at.offset(0, 1, 0))) else {
            panic!("Sign is missing")
        };
        assert_eq!((sign.front[1].as_str(), sign.front[3].as_str()), ("Wörld ☃", "😀"));
    }
    assert!(matches!(storage.load_chunk(data, rc_world::Dim::Overworld, ChunkPos::new(500, 500)), Loaded::Missing));
}

#[test]
fn region_file_survives_many_rewrites() {
    let dir = Dir::new("region");
    let mut rng = Rng::new(7);
    let mut expected: Vec<Option<Vec<u8>>> = vec![None; 64];
    let pack = |raw: &[u8]| {
        use std::io::Write;
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::none());
        e.write_all(raw).unwrap();
        e.finish().unwrap()
    };
    for round in 0..6 {
        // Open again, so that the file header is checked too
        let regions = Regions::new(dir.to_path_buf()).unwrap();
        for (i, value) in expected.iter().enumerate() {
            assert_eq!(regions.read(ChunkPos::new(i as i32 - 32, 3)).unwrap(), *value, "Round {round}");
        }
        for _ in 0..120 {
            let i = rng.below(64) as usize;
            // Occasionally larger than 1 MiB, that ends up in a file of its own
            let size = if rng.below(40) == 0 { 1_200_000 } else { rng.below(20_000) as usize };
            let raw: Vec<u8> = (0..size).map(|_| rng.next_u64() as u8).collect();
            regions.write(ChunkPos::new(i as i32 - 32, 3), &pack(&raw)).unwrap();
            expected[i] = Some(raw);
        }
    }
    let size: u64 = fs::read_dir(&*dir).unwrap().map(|f| f.unwrap().metadata().unwrap().len()).sum();
    let payload: usize = expected.iter().flatten().map(Vec::len).sum();
    assert!(size < payload as u64 * 3 + (1 << 20), "Space is not reused: {size} for {payload}");
}

#[test]
fn damaged_chunks_are_kept_aside() {
    let Some(data) = game() else { return };
    let dir = Dir::new("damaged");
    let pos = ChunkPos::new(1, 2);
    {
        let regions = Regions::new(dir.join("dimensions/minecraft/overworld/region")).unwrap();
        use std::io::Write;
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(b"\x0a\x00\x00not nbt").unwrap();
        regions.write(pos, &e.finish().unwrap()).unwrap();
    }
    let storage = Storage::open(&dir).unwrap();
    let Loaded::Damaged(message) = storage.load_chunk(data, rc_world::Dim::Overworld, pos) else {
        panic!("Damage not detected")
    };
    assert!(message.contains("Raw data is in"), "{message}");
    assert_eq!(fs::read_dir(dir.join("corrupt")).unwrap().count(), 1);
}

#[test]
fn world_can_only_be_opened_once() {
    let dir = Dir::new("lock");
    let first = Storage::open(&dir).unwrap();
    assert!(Storage::open(&dir).is_err());
    drop(first);
    assert!(Storage::open(&dir).is_ok());
}

#[test]
fn old_layouts_are_refused_untouched() {
    let dir = Dir::new("old");
    fs::create_dir_all(dir.join("region")).unwrap();
    assert!(Storage::open(&dir).is_err_and(|e| e.to_string().contains("before 26.1")));
    assert_eq!(fs::read_dir(&*dir).unwrap().count(), 1);
}

#[test]
fn players_and_level_round_trip() {
    let dir = Dir::new("players");
    let storage = Storage::open(&dir).unwrap();
    let id = Uuid::offline("Tester");
    assert!(storage.load_player(id).unwrap().is_none());
    let tag = Compound::new().with("Health", 12.5f32).with("Name", "ö");
    storage.save_player(id, tag.clone()).unwrap();
    storage.save_player(id, tag.clone()).unwrap();
    assert_eq!(storage.load_player(id).unwrap(), Some(tag));
    let records = |time: i64| Records {
        level: Compound::new().with("Time", time),
        generator: Compound::new().with("seed", time),
        ..Records::default()
    };
    assert!(storage.load_records().unwrap().is_none());
    storage.save_records(records(98)).unwrap();
    storage.save_records(records(99)).unwrap();
    let read = storage.load_records().unwrap().unwrap();
    // The generator is fixed from the first save on.
    assert_eq!((read.level.int("Time"), read.generator.int("seed")), (Some(99), Some(98)));
}
