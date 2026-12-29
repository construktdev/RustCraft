//! Comparison with values computed by the installed game itself.
//!
//! The values come from recordings of the running game. They are not part of the project, so these
//! checks only run on request:
//! `RUSTCRAFT_REFERENCE=file cargo test -p rc-world reference -- --ignored`

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use rc_protocol::BlockPos;
use serde_json::Value;

use super::World;
use super::climate::{Area, Biomes};
use super::density::{Compiler, Context};
use super::noise::Volume;
use super::proto::Proto;
use super::random::Random;
use super::region::Region;
use crate::dim::Dim;

enum Values {
    Floats(Vec<f32>),
    Ints(Vec<i32>),
}

pub struct Reference(BTreeMap<String, Values>);

impl Reference {
    pub fn load(variable: &str) -> Self {
        let path = std::env::var(variable).unwrap_or_else(|_| panic!("{variable} is missing"));
        let raw = std::fs::read(&path).unwrap();
        let mut entries = BTreeMap::new();
        let mut rest = &raw[..];
        let mut take = |n: usize| {
            let (head, tail) = rest.split_at(n);
            rest = tail;
            (head, tail.is_empty())
        };
        loop {
            let len = u16::from_be_bytes(take(2).0.try_into().unwrap());
            let name = String::from_utf8(take(usize::from(len)).0.to_vec()).unwrap();
            let kind = take(1).0[0];
            let count = u32::from_be_bytes(take(4).0.try_into().unwrap()) as usize;
            let (body, end) = take(count * 4);
            let words = body.chunks_exact(4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
            let values = match kind {
                0 => Values::Floats(words.map(f32::from_bits).collect()),
                _ => Values::Ints(words.map(|w| w as i32).collect()),
            };
            entries.insert(name, values);
            if end {
                return Self(entries);
            }
        }
    }

    fn text(&self, name: &str) -> String {
        String::from_utf8(self.ints(name).iter().map(|code| *code as u8).collect()).unwrap()
    }

    pub fn ints(&self, name: &str) -> &[i32] {
        match &self.0[name] {
            Values::Ints(values) => values,
            Values::Floats(_) => panic!("{name} contains decimal numbers"),
        }
    }
}

pub fn game_data() -> &'static rc_data::GameData {
    let path = std::env::var("RUSTCRAFT_DATA")
        .map_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata"), Into::into);
    rc_data::init(&path).unwrap()
}

/// Counts deviations and remembers the largest.
#[derive(Default)]
struct Tally {
    same: usize,
    different: usize,
    worst: f32,
}

impl Tally {
    fn add(&mut self, ours: &[f32], theirs: &[f32]) {
        assert_eq!(ours.len(), theirs.len());
        for (a, b) in ours.iter().zip(theirs) {
            if a.to_bits() == b.to_bits() || a == b {
                self.same += 1;
            } else {
                self.different += 1;
                self.worst = self.worst.max((a - b).abs());
            }
        }
    }
}

#[test]
#[ignore = "needs values from the installed game"]
fn reference_density() {
    let reference = Reference::load("RUSTCRAFT_REFERENCE");
    let data = game_data();
    let mut tallies: BTreeMap<String, Tally> = BTreeMap::new();
    let seeds: Vec<&str> = reference.0.keys().filter_map(|k| k.strip_suffix("/points")).collect();
    for seed in seeds {
        let base = Random::wide(seed.parse().unwrap()).positional();
        let rules = data.worldgen.rules().unwrap();
        let mut compiler = Compiler::new(&rules, base, None).unwrap();
        let points = reference.ints(&format!("{seed}/points"));
        for (key, values) in &reference.0 {
            let Values::Floats(values) = values else { continue };
            let Some(rest) = key.strip_prefix(&format!("{seed}/")) else { continue };
            let (kind, rest) = rest.split_once('/').unwrap();
            let mut ours = vec![0.0; values.len()];
            if kind == "noise" {
                let noise = compiler.noise(&Value::from(format!("minecraft:{rest}"))).unwrap();
                for (slot, p) in ours.iter_mut().zip(points.chunks_exact(3)) {
                    *slot = noise.at(f64::from(p[0]) * 0.7, f64::from(p[1]) * 1.3, f64::from(p[2]) * 0.7);
                }
                tallies.entry(key.replace(seed, "")).or_default().add(&ours, values);
                continue;
            }
            let parts: Vec<&str> = rest.split('/').collect();
            let name = if kind == "point" { rest.to_owned() } else { parts[..parts.len() - 2].join("/") };
            let function = compiler.compile(&Value::from(format!("minecraft:{name}"))).unwrap();
            if kind == "point" {
                let mut context = Context::uncached();
                for (slot, p) in ours.iter_mut().zip(points.chunks_exact(3)) {
                    *slot = function.at(&mut context, p[0], p[1], p[2]);
                }
            } else {
                let [x, z] = [2, 1].map(|i| parts[parts.len() - i].parse::<i32>().unwrap() * 16);
                let volume = match kind {
                    "blocks" => Volume::blocks([16, 384, 16], [x, -64, z]),
                    "quarts" => Volume::new([4, 96, 4], [x, -64, z], [4, 4, 4]),
                    _ => Volume::blocks([16, 1, 16], [x, 0, z]),
                };
                function.fill(&mut Context::new(None), &volume, &mut ours);
            }
            tallies.entry(format!("{kind}/{name}")).or_default().add(&ours, values);
        }
    }
    let mut bad = 0;
    for (name, tally) in &tallies {
        if tally.different > 0 {
            bad += 1;
            println!("{name}: {} equal, {} different, up to {}", tally.same, tally.different, tally.worst);
        }
    }
    println!("{} sequences, {bad} of them differ", tallies.len());
    assert_eq!(bad, 0);
}

#[test]
#[ignore = "needs values from the installed game"]
fn reference_terrain() {
    let reference = Reference::load("RUSTCRAFT_REFERENCE");
    let data = game_data();
    let names = data.registry("minecraft:worldgen/biome");
    let mut bad = 0;
    for seed in reference.0.keys().filter_map(|k| k.strip_suffix("/origin")) {
        let world = World::new(data, Dim::Overworld, seed.parse().unwrap(), false).unwrap();
        let origin = world.origin();
        println!("Seed {seed}: start chunk {origin:?}, expected {:?}", reference.ints(&format!("{seed}/origin")));
        bad += usize::from(reference.ints(&format!("{seed}/origin")) != [origin.0, origin.1]);
        for key in reference.0.keys().filter(|k| k.starts_with(&format!("{seed}/biomes/"))) {
            let place = key.strip_prefix(&format!("{seed}/biomes/")).unwrap();
            let (x, z) =
                place.split_once('/').map(|(x, z)| (x.parse::<i32>().unwrap(), z.parse::<i32>().unwrap())).unwrap();
            let biomes: Vec<_> =
                (0..9).map(|i| std::sync::Arc::new(world.biomes(x - 1 + i % 3, z - 1 + i / 3))).collect();
            let expected = reference.ints(key);
            let wrong = biomes[4].iter().zip(expected).filter(|(a, b)| i32::from(**a) != **b).count();
            let mut seen: Vec<_> = biomes[4].iter().map(|b| names[usize::from(*b)].as_str()).collect();
            seen.sort_unstable();
            seen.dedup();
            println!("{place}: biomes {wrong} different, {seen:?}");
            bad += wrong;
            let area = Area::new(std::array::from_fn(|i| &*biomes[i]), x, z, world.zoom);
            let stages = world.stages(x, z, biomes[4].clone(), &area);
            for (name, blocks) in ["fill", "surface", "carved"].iter().zip(&stages) {
                let expected = reference.ints(&format!("{seed}/{name}/{place}"));
                let wrong: Vec<usize> = (0..blocks.len()).filter(|i| i32::from(blocks[*i]) != expected[*i]).collect();
                println!("{place}: {name} {} different", wrong.len());
                for i in wrong.iter().take(12) {
                    let (x, y, z) = (i / 384 % 16, *i as i32 % 384 - 64, i / 384 / 16);
                    let [ours, theirs] = [blocks[*i], expected[*i] as u16].map(|s| data.describe(s));
                    println!("  {x} {y} {z}: {ours}, expected {theirs}");
                }
                bad += wrong.len();
            }
        }
    }
    assert_eq!(bad, 0);
}

/// Chunks that are created one after another and influence each other.
struct Fields<'a> {
    world: &'a World,
    biomes: BTreeMap<(i32, i32), Arc<Biomes>>,
    chunks: BTreeMap<(i32, i32), Proto>,
    done: BTreeSet<(i32, i32)>,
}

impl<'a> Fields<'a> {
    const fn new(world: &'a World) -> Self {
        Self { world, biomes: BTreeMap::new(), chunks: BTreeMap::new(), done: BTreeSet::new() }
    }

    fn biomes(&mut self, x: i32, z: i32) -> Arc<Biomes> {
        self.biomes.entry((x, z)).or_insert_with(|| Arc::new(self.world.biomes(x, z))).clone()
    }

    fn terrain(&mut self, x: i32, z: i32) {
        if !self.chunks.contains_key(&(x, z)) {
            let around: [_; 9] = std::array::from_fn(|i| self.biomes(x - 1 + i as i32 % 3, z - 1 + i as i32 / 3));
            let area = Area::new(around.each_ref().map(|b| &**b), x, z, self.world.zoom);
            let proto = self.world.terrain(x, z, around[4].clone(), &area);
            self.chunks.insert((x, z), proto);
        }
    }

    fn decorate(&mut self, x: i32, z: i32, watch: impl FnMut(usize, u16, &mut Region<'_>, &mut Random)) {
        if !self.done.insert((x, z)) {
            return;
        }
        let places: [_; 9] = std::array::from_fn(|i| (x - 1 + i as i32 % 3, z - 1 + i as i32 / 3));
        places.iter().for_each(|(x, z)| self.terrain(*x, *z));
        let mut taken = places.map(|place| self.chunks.remove(&place).unwrap());
        self.world.decorate(taken.each_mut(), watch);
        self.chunks.extend(places.into_iter().zip(taken));
    }
}

#[test]
#[ignore = "needs values from the installed game"]
fn reference_features() {
    let reference = Reference::load("RUSTCRAFT_REFERENCE");
    let data = game_data();
    let world = World::new(data, Dim::Overworld, 42, std::env::var_os("RUSTCRAFT_STRUCTURES").is_some()).unwrap();
    let mut names: BTreeMap<(i32, i32), String> = BTreeMap::new();
    let mut bad = 0;
    for line in reference.text("names").lines() {
        let mut parts = line.splitn(3, ' ');
        let mut number = || parts.next().unwrap().parse::<i32>().unwrap();
        let key = (number(), number());
        let name = parts.next().unwrap().rsplit("minecraft:").next().unwrap().trim_end_matches(']').to_owned();
        if key.1 < 1000 {
            let own = &world.growth.steps[key.0 as usize][key.1 as usize].name;
            if *own != name {
                bad += 1;
                println!("Order {key:?}: {own} instead of {name}");
            }
        }
        names.insert(key, name);
    }
    let mut stats: BTreeMap<(i32, i32), [usize; 3]> = BTreeMap::new();
    let mut fields = Fields::new(&world);
    let places = std::env::var("RUSTCRAFT_PLACES").unwrap();
    let places: Vec<i32> = places.split_whitespace().filter_map(|n| n.parse().ok()).collect();
    let barrier = data.parse_state("barrier").unwrap();
    for place in places.chunks_exact(2) {
        let (cx, cz) = (place[0], place[1]);
        for k in 0..9 {
            let (x, z) = (cx - 1 + k % 3, cz - 1 + k / 3);
            if fields.done.contains(&(x, z)) {
                continue;
            }
            let trace = reference.ints(&format!("trace/{x}/{z}"));
            let mut records = BTreeMap::new();
            let mut at = 0;
            while at < trace.len() {
                let count = trace[at + 3] as usize;
                let writes: Vec<(BlockPos, u16)> = trace[at + 4..at + 4 + count * 4]
                    .chunks_exact(4)
                    .map(|w| (BlockPos::new(w[0], w[1], w[2]), w[3] as u16))
                    .filter(|w| w.1 != barrier)
                    .collect();
                records.insert((trace[at], trace[at + 1]), (trace[at + 2], writes));
                at += 4 + count * 4;
            }
            fields.decorate(x, z, |step, index, region, random| {
                let key = (step as i32, i32::from(index));
                let writes = std::mem::take(&mut region.writes);
                let stat = stats.entry(key).or_default();
                stat[0] += 1;
                let Some((check, expected)) = records.remove(&key) else {
                    println!("{x} {z}: {} does not occur in the game", names[&key]);
                    stat[1] += 1;
                    return;
                };
                let check = random.int() == check;
                let ore = names[&key].starts_with("ore_");
                let same = if ore {
                    // Here the recording only knows the difference between before and after.
                    let mut changes: BTreeMap<[i32; 3], [u16; 2]> = BTreeMap::new();
                    for (p, before, after) in &writes {
                        changes.entry([p.x, p.y, p.z]).or_insert([*before; 2])[1] = *after;
                    }
                    changes.retain(|_, [before, after]| before != after);
                    changes.into_iter().map(|(p, [_, after])| (p, after)).collect::<BTreeMap<_, _>>()
                        == expected.iter().map(|(p, state)| ([p.x, p.y, p.z], *state)).collect()
                } else {
                    // In the game, creatures clear their place once per head.
                    let once = |list: Vec<(BlockPos, u16)>| -> Vec<(BlockPos, u16)> {
                        let mut list = list;
                        list.dedup();
                        list
                    };
                    once(writes.iter().map(|w| (w.0, w.2)).collect()) == once(expected.clone())
                };
                if same && check {
                    return;
                }
                stat[if same { 2 } else { 1 }] += 1;
                if stat[1] + stat[2] <= 2 {
                    println!(
                        "{x} {z}: {} with {} instead of {} blocks, random {check}",
                        names[&key],
                        writes.len(),
                        expected.len()
                    );
                    let differs = writes.iter().zip(&expected).position(|(a, b)| (a.0, a.2) != *b);
                    let first = differs.unwrap_or(writes.len().min(expected.len()));
                    for i in first.saturating_sub(1)..first + 3 {
                        let show =
                            |p: BlockPos, state: u16| format!("{} {} {} {}", p.x, p.y, p.z, data.describe(state));
                        let own = writes.get(i).map_or("-".into(), |w| show(w.0, w.2) + " was " + &data.describe(w.1));
                        println!("    {i}: {own} | {}", expected.get(i).map_or("-".into(), |w| show(w.0, w.1)));
                    }
                }
                // Continue with the state of the game, otherwise nothing but consequential errors
                // follow.
                writes.iter().rev().for_each(|(p, before, _)| _ = region.set_quietly(*p, *before));
                expected.iter().for_each(|(p, state)| _ = region.set_quietly(*p, *state));
                region.writes.clear();
            });
            for (key, (_, writes)) in records {
                if key.1 >= 1000 && writes.is_empty() {
                    continue;
                }
                println!("{x} {z}: {} is missing with {} blocks", names[&key], writes.len());
                bad += 1;
            }
        }
        let chunk = &fields.chunks[&(cx, cz)];
        let expected = reference.ints(&format!("blocks/{cx}/{cz}"));
        // The game reads sections made entirely of air as ordinary air.
        let is_air = |state: i32| data.is_air(state as u16);
        let differs = |own: u16, game: i32| i32::from(own) != game && !(data.is_air(own) && is_air(game));
        let blocks = chunk.blocks.iter().zip(expected).filter(|(a, b)| differs(**a, **b)).count();
        let heights = reference.ints(&format!("heights/{cx}/{cz}"));
        let heights = chunk.heights.iter().flatten().zip(heights).filter(|(a, b)| i32::from(**a) != **b).count();
        if blocks + heights > 0 {
            println!("{cx} {cz}: {blocks} blocks and {heights} heights different in the end");
            bad += 1;
        }
    }
    println!("--- Feature: runs, different blocks, different random");
    for (key, [runs, writes, random]) in &stats {
        if writes + random > 0 {
            println!("{:?} {}: {runs} {writes} {random}", key, names[key]);
            bad += 1;
        }
    }
    println!("{} features compared", stats.len());
    assert_eq!(bad, 0);
}

#[test]
#[ignore = "only measures speed"]
fn measure_stages() {
    use std::time::Instant;
    let world = World::new(game_data(), Dim::Overworld, 42, false).unwrap();
    let mut fields = Fields::new(&world);
    let mut lap = Instant::now();
    let mut show = |name: &str, count: i32| {
        println!("{name}: {:.2} ms", lap.elapsed().as_secs_f64() * 1000.0 / f64::from(count));
        lap = Instant::now();
    };
    let area = |r: i32| (-r..=r).flat_map(move |x| (-r..=r).map(move |z| (x, z)));
    area(9).for_each(|(x, z)| _ = fields.biomes(x, z));
    show("Biome", 361);
    area(8).for_each(|(x, z)| fields.terrain(x, z));
    show("Terrain", 289);
    for (x, z) in [(0, 0), (1, 1), (2, 2), (3, 3)] {
        let around: [_; 9] = std::array::from_fn(|i| fields.biomes(x - 1 + i as i32 % 3, z - 1 + i as i32 / 3));
        let area = Area::new(around.each_ref().map(|b| &**b), x, z, world.zoom);
        println!("{:?}", world.stage_times(x, z, around[4].clone(), &area));
    }
    show("-", 1);
    let mut times: BTreeMap<(usize, u16), f64> = BTreeMap::new();
    for (x, z) in area(7) {
        let mut mark = Instant::now();
        fields.decorate(x, z, |step, index, region, _| {
            region.writes.clear();
            *times.entry((step, index)).or_default() += mark.elapsed().as_secs_f64() * 1000.0 / 225.0;
            mark = Instant::now();
        });
    }
    show("Vegetation", 225);
    let mut times: Vec<_> = times.into_iter().collect();
    times.sort_by(|a, b| b.1.total_cmp(&a.1));
    for ((step, index), time) in times.iter().take(14) {
        println!("  {} {time:.3} ms", world.growth.steps[*step][usize::from(*index)].name);
    }
}

#[test]
#[ignore = "only searches for places"]
fn list_biome_places() {
    let data = game_data();
    let names = data.registry("minecraft:worldgen/biome");
    let world = World::new(data, Dim::Overworld, 42, false).unwrap();
    let mut found: BTreeMap<u8, (i32, i32)> = BTreeMap::new();
    for i in 0..60_000 {
        let (x, z) = ((i % 245 - 122) * 6, (i / 245 - 122) * 6);
        for biome in world.biomes(x, z) {
            found.entry(biome).or_insert((x, z));
        }
    }
    for (biome, (x, z)) in &found {
        eprintln!("{} {x} {z}", names[usize::from(*biome)]);
    }
    println!("PLACES {}", found.values().map(|(x, z)| format!("{x} {z}")).collect::<Vec<_>>().join(" "));
}

/// Shows where structures are and, on request, the pieces of those in individual chunks.
#[test]
#[ignore = "only searches for places"]
fn list_structure_places() {
    let world = World::new(game_data(), Dim::Overworld, 42, true).unwrap();
    let structures = world.structures.as_ref().unwrap();
    let number = |name: &str, default: i32| std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default);
    let (cx, cz, reach) = (number("CX", 0), number("CZ", 0), number("REACH", 120));
    let mut found: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut times: BTreeMap<&str, f64> = BTreeMap::new();
    for (x, z) in (cx - reach..=cx + reach).flat_map(|x| (cz - reach..=cz + reach).map(move |z| (x, z))) {
        let begin = std::time::Instant::now();
        for start in structures.begin(&world, x, z) {
            let name = structures.kinds[start.kind].name;
            *times.entry(name).or_default() += begin.elapsed().as_secs_f64() * 1000.0;
            found.entry(name).or_default().push(format!("{x} {z}"));
            if reach < 12 {
                for piece in &start.pieces {
                    let (a, b) = (piece.bounds.min, piece.bounds.max);
                    println!("PIECE {name} {x} {z} {} {} {} {} {} {}", a.x, a.y, a.z, b.x, b.y, b.z);
                }
            }
        }
    }
    for (name, places) in found {
        let time = times[name] / places.len() as f64;
        println!(
            "{name} {} ({time:.1} ms): {}",
            places.len(),
            places.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
        );
    }
}

/// Whole chunks from the game: `terrain/x/z`, `biomes/x/z` and `full/x/z`. The dimension comes from
/// `RUSTCRAFT_DIMENSION`, the seed from `RUSTCRAFT_SEED`.
#[test]
#[ignore = "needs values from the installed game"]
fn reference_chunks() {
    let reference = Reference::load("RUSTCRAFT_REFERENCE");
    let data = game_data();
    let dim = std::env::var("RUSTCRAFT_DIMENSION").map_or(Dim::Nether, |name| Dim::by_name(&name).unwrap());
    let seed = std::env::var("RUSTCRAFT_SEED").map_or(42, |seed| seed.parse().unwrap());
    let world = World::new(data, dim, seed, std::env::var_os("RUSTCRAFT_STRUCTURES").is_some()).unwrap();
    let show = std::env::var_os("RUSTCRAFT_SHOW").is_some();
    let names = data.registry("minecraft:worldgen/biome");
    let is_air = |state: i32| data.is_air(state as u16);
    let heights = (dim.min_y() + 64) as usize..(dim.max_y() + 64) as usize;
    let compare = |what: &str, place: (i32, i32), ours: &[u16]| {
        let expected = reference.ints(&format!("{what}/{}/{}", place.0, place.1));
        let differs =
            |i: &usize| i32::from(ours[*i]) != expected[*i] && !(data.is_air(ours[*i]) && is_air(expected[*i]));
        let wrong: Vec<usize> = (0..ours.len()).filter(|i| heights.contains(&(i % 384))).filter(differs).collect();
        let mut kinds: BTreeMap<(String, String), usize> = BTreeMap::new();
        for i in &wrong {
            let pair = [ours[*i], expected[*i] as u16].map(|s| data.describe(s));
            *kinds.entry(pair.into()).or_default() += 1;
        }
        let mut kinds: Vec<_> = kinds.into_iter().collect();
        kinds.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        println!("{what} {place:?}: {} different", wrong.len());
        for ((ours, theirs), count) in kinds.iter().take(8) {
            println!("    {count} times {ours} instead of {theirs}");
        }
        if show {
            for i in wrong.iter().take(10) {
                let p =
                    (place.0 * 16 + (i / 384 % 16) as i32, (i % 384) as i32 - 64, place.1 * 16 + (i / 384 / 16) as i32);
                println!("    at {p:?}: {}", data.describe(ours[*i]));
            }
        }
        wrong.len()
    };
    let mut bad = 0;
    let mut fields = Fields::new(&world);
    let places: Vec<(i32, i32)> = reference
        .0
        .keys()
        .filter_map(|key| key.strip_prefix("terrain/")?.split_once('/'))
        .map(|(x, z)| (x.parse().unwrap(), z.parse().unwrap()))
        .collect();
    let mut decorated = 0;
    for &(x, z) in &places {
        fields.terrain(x, z);
        bad += compare("terrain", (x, z), &fields.chunks[&(x, z)].blocks);
        let expected = reference.ints(&format!("biomes/{x}/{z}"));
        let biomes = fields.biomes(x, z);
        // Outside of the dimension the game repeats the outermost layer.
        let wrong = biomes.iter().zip(expected).filter(|(a, b)| i32::from(**a) != **b).count();
        let mut seen: Vec<_> = biomes.iter().map(|b| names[usize::from(*b)].as_str()).collect();
        seen.sort_unstable();
        seen.dedup();
        println!("biomes: {wrong} different, {seen:?}");
        bad += wrong;
    }
    for (x, z) in places {
        let mut fields = Fields::new(&world);
        for i in 0..9 {
            fields.decorate(x - 1 + i / 3, z - 1 + i % 3, |_, _, region, _| region.writes.clear());
        }
        decorated += compare("full", (x, z), &fields.chunks[&(x, z)].blocks);
    }
    println!("{bad} differences in the terrain, {decorated} after the decoration");
    assert_eq!(bad, 0);
}
