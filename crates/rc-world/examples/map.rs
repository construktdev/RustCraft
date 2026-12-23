//! Draws a map section and a cross-section of the generator as a PNG and measures the speed.
//!
//! `cargo run --release -p rc-world --example map -- <seed> <output.png> [chunks] [blocks per
//! pixel]`

use std::io::Write as _;
use std::time::Instant;

use rc_data::GameData;
use rc_world::chunk::{Chunk, ChunkPos, MIN_Y};
use rc_world::generator::Generator;
use rc_world::light;

fn color(data: &GameData, state: u16) -> [u8; 3] {
    let name = data.block(state).short_name();
    let table: &[(&str, [u8; 3])] = &[
        ("water", [50, 90, 200]),
        ("kelp", [45, 95, 170]),
        ("seagrass", [50, 110, 180]),
        ("lava", [250, 110, 10]),
        ("snow", [245, 250, 255]),
        ("ice", [160, 190, 250]),
        ("cherry_leaves", [240, 170, 200]),
        ("birch_leaves", [110, 150, 80]),
        ("spruce_leaves", [50, 85, 60]),
        ("dark_oak_leaves", [40, 80, 25]),
        ("jungle_leaves", [40, 140, 20]),
        ("acacia_leaves", [120, 140, 50]),
        ("leaves", [60, 120, 40]),
        ("_log", [100, 75, 45]),
        ("diamond", [90, 235, 225]),
        ("gold", [250, 210, 60]),
        ("iron", [215, 170, 140]),
        ("coal", [30, 30, 30]),
        ("redstone", [220, 20, 20]),
        ("lapis", [30, 70, 200]),
        ("copper", [200, 110, 70]),
        ("emerald", [20, 200, 80]),
        ("red_sand", [190, 105, 40]),
        ("sand", [220, 210, 160]),
        ("terracotta", [165, 95, 65]),
        ("podzol", [95, 65, 30]),
        ("mycelium", [115, 100, 110]),
        ("mud", [60, 58, 62]),
        ("coarse_dirt", [120, 85, 60]),
        ("dirt", [135, 97, 67]),
        ("gravel", [130, 125, 125]),
        ("clay", [160, 165, 178]),
        ("bedrock", [20, 20, 20]),
        ("deepslate", [75, 75, 80]),
        ("tuff", [100, 102, 95]),
        ("granite", [150, 105, 85]),
        ("diorite", [190, 190, 192]),
        ("andesite", [135, 136, 137]),
        ("calcite", [225, 225, 220]),
        ("stone", [125, 125, 125]),
        ("lily_pad", [30, 120, 50]),
        ("grass", [105, 165, 65]),
        ("fern", [95, 145, 65]),
    ];
    table.iter().find(|(key, _)| name.contains(key)).map_or([210, 60, 160], |(_, c)| *c)
}

fn png(path: &str, width: usize, pixels: &[[u8; 3]]) {
    let height = pixels.len() / width;
    let mut raw = Vec::with_capacity(pixels.len() * 3 + height);
    for row in pixels.chunks(width) {
        raw.push(0);
        row.iter().for_each(|p| raw.extend_from_slice(p));
    }
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(6));
    zlib.write_all(&raw).unwrap();
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8], body: &[u8]| {
        out.extend((body.len() as u32).to_be_bytes());
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(body);
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out.extend(crc.sum().to_be_bytes());
    };
    let mut header = Vec::new();
    header.extend((width as u32).to_be_bytes());
    header.extend((height as u32).to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    chunk(b"IHDR", &header);
    chunk(b"IDAT", &zlib.finish().unwrap());
    chunk(b"IEND", &[]);
    std::fs::write(path, out).unwrap();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let seed: i64 = args.first().and_then(|s| s.parse().ok()).unwrap_or(1);
    let path = args.get(1).map_or("map.png", String::as_str);
    let size: i32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(48);
    let data = rc_data::init(std::path::Path::new("data/26.3.rcdata")).unwrap();
    let generator = Generator::terrain(data, seed, true).unwrap();
    let zoom: i32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1);
    let spawn = generator.find_spawn();
    println!("Spawn: {spawn:?}");
    let origin = ChunkPos::of(spawn).offset(-size / 2, -size / 2);

    let start = Instant::now();
    for i in 0..200 {
        std::hint::black_box(generator.generate(data, origin.offset(i % 20 * 3, i / 20 * 3)));
    }
    println!("Generation: {:.0} us per chunk on one core", start.elapsed().as_secs_f64() * 1e6 / 200.0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let start = Instant::now();
    // Row by row, so that neighbors share their preparatory work as when loading in the game
    let next = std::sync::atomic::AtomicI32::new(0);
    let mut chunks: Vec<(i32, Chunk)> = std::thread::scope(|scope| {
        let work = || {
            let cells = std::iter::from_fn(|| Some(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
            let cells = cells.take_while(|i| *i < size * size);
            cells.map(|i| (i, generator.generate(data, origin.offset(i % size, i / size)))).collect::<Vec<_>>()
        };
        let parts: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        parts.into_iter().flat_map(|p| p.join().unwrap()).collect()
    });
    chunks.sort_unstable_by_key(|(i, _)| *i);
    let chunks: Vec<Chunk> = chunks.into_iter().map(|(_, chunk)| chunk).collect();
    println!("{} chunks in {:.2} s on {threads} threads", chunks.len(), start.elapsed().as_secs_f64());

    let at = |x: i32, z: i32| &chunks[(z * size + x) as usize];
    let start = Instant::now();
    let mut lights = 0;
    for z in 1..(size - 1).min(20) {
        for x in 1..(size - 1).min(20) {
            let area = std::array::from_fn(|i| at(x + i as i32 % 3 - 1, z + i as i32 / 3 - 1));
            std::hint::black_box(light::light_chunk(data, area));
            lights += 1;
        }
    }
    println!("Light: {:.0} us per chunk", start.elapsed().as_secs_f64() * 1e6 / f64::from(lights));
    let mut out = Vec::new();
    let start = Instant::now();
    let biomes = data.registry("minecraft:worldgen/biome").len();
    let mut bytes = 0;
    for chunk in chunks.iter().take(400) {
        out.clear();
        rc_world::chunk::encode_chunk(data, chunk, [None; 4], None, biomes, &mut out);
        bytes += out.len();
    }
    let count = chunks.len().min(400);
    println!(
        "Encoding: {:.0} us, {} bytes per chunk",
        start.elapsed().as_secs_f64() * 1e6 / count as f64,
        bytes / count
    );
    let memory: usize = chunks.iter().map(Chunk::memory).sum();
    println!("Memory: {} KiB per chunk without light", memory / chunks.len() / 1024);

    let width = (size * 16 / zoom) as usize;
    let mut pixels = Vec::with_capacity(width * (width + 400));
    let top = |x: i32, z: i32| {
        let chunk = at(x >> 4, z >> 4);
        i32::from(chunk.heights.surface[((z & 15) << 4 | x & 15) as usize]) + MIN_Y - 1
    };
    for z in (0..width as i32).map(|z| z * zoom) {
        for x in (0..width as i32).map(|x| x * zoom) {
            let y = top(x, z);
            let mut c = color(data, at(x >> 4, z >> 4).get(x, y, z));
            let shade = if z >= zoom { (y - top(x, z - zoom)).clamp(-3, 3) * 9 } else { 0 };
            c = c.map(|v| (i32::from(v) + shade).clamp(0, 255) as u8);
            pixels.push(c);
        }
    }
    // Cross-section through the center in full resolution
    let z = size * 8;
    for y in (MIN_Y..220).rev() {
        for x in (0..width as i32).map(|x| x + (size * 16 - width as i32) / 2) {
            let state = at(x >> 4, z >> 4).get(x, y, z);
            pixels.push(if state == 0 { [190, 215, 250] } else { color(data, state) });
        }
    }
    png(path, width, &pixels);
}
