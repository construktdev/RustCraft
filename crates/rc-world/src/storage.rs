//! Saving and loading of the world, chunks and players in the usual Java Edition format.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::{GzEncoder, ZlibEncoder};
use rc_data::{GameData, short};
use rc_protocol::{BlockPos, Compound, Nbt, Reader, Uuid};

use crate::chunk::{BlockEntity, Chunk, ChunkPos, LightSection, MIN_Y, SECTIONS, Section, relative};
use crate::dim::Dim;
use crate::palette::{BiomeStorage, BlockStorage, VOLUME, pack_values, unpack_values};
use crate::region::Regions;

/// Oldest data version with today's section layout (1.18).
const MIN_DATA_VERSION: i64 = 2860;
const BIOMES: &str = "minecraft:worldgen/biome";

/// Renamed blocks from older worlds.
const RENAMED: [(&str, &str); 2] =
    [("minecraft:grass", "minecraft:short_grass"), ("minecraft:chain", "minecraft:iron_chain")];

/// What is saved about the world as a whole. Since 26.1 the game spreads it over `level.dat` and
/// separate files in `data/minecraft`.
#[derive(Clone, Default)]
pub struct Records {
    pub level: Compound,
    pub rules: Compound,
    pub weather: Compound,
    pub clocks: Compound,
    pub scoreboard: Compound,
    /// Seed and generators of all dimensions. Fixed when the world is created, so an existing file
    /// stays untouched.
    pub generator: Compound,
}

const GENERATOR: &str = "world_gen_settings";

pub struct Storage {
    root: PathBuf,
    regions: [Regions; Dim::ALL.len()],
    /// Holds the lock as long as the server runs.
    _lock: File,
}

/// Result of a loading attempt.
pub enum Loaded {
    Chunk(Box<Chunk>),
    /// Never generated, or stored unfinished by another server
    Missing,
    /// Unreadable. The raw data was put aside before anything overwrites it.
    Damaged(String),
}

impl Storage {
    pub fn open(root: &Path) -> io::Result<Self> {
        // Before 26.1 the chunks of the Overworld were directly in the world folder. Without a
        // notice an empty world would be created next to them.
        if root.join("region").is_dir() && !root.join("dimensions/minecraft/overworld/region").is_dir() {
            return Err(io::Error::other(
                "It still has the layout from before 26.1. Open it once with Minecraft 26.3, which converts it",
            ));
        }
        fs::create_dir_all(root.join("players/data"))?;
        let mut lock = File::options().write(true).create(true).truncate(false).open(root.join("session.lock"))?;
        lock.try_lock().map_err(|_| {
            io::Error::other(format!("The world {} is already open in another program", root.display()))
        })?;
        lock.set_len(0)?;
        lock.write_all("\u{2603}".as_bytes())?;
        let folder = |dim: Dim| root.join("dimensions/minecraft").join(short(dim.name())).join("region");
        let [overworld, nether, end] = Dim::ALL.map(|dim| Regions::new(folder(dim)));
        let regions = [overworld?, nether?, end?];
        Ok(Self { root: root.to_owned(), regions, _lock: lock })
    }

    pub fn load_chunk(&self, data: &GameData, dim: Dim, pos: ChunkPos) -> Loaded {
        let raw = match self.regions[dim as usize].read(pos) {
            Ok(Some(raw)) => raw,
            Ok(None) => return Loaded::Missing,
            Err(e) => return Loaded::Damaged(format!("Chunk {},{}: {e}", pos.x, pos.z)),
        };
        let parsed = Nbt::read_named(&mut Reader::new(&raw)).map_err(|e| e.to_string());
        let result = parsed.and_then(|nbt| match &nbt {
            Nbt::Compound(tag) => chunk_from_nbt(data, tag, dim, pos),
            _ => Err("Root is not a compound".into()),
        });
        match result {
            Ok(Some(chunk)) => Loaded::Chunk(Box::new(chunk)),
            Ok(None) => Loaded::Missing,
            Err(e) => {
                let place = match dim {
                    Dim::Overworld => "",
                    Dim::Nether => "nether.",
                    Dim::End => "end.",
                };
                let kept = self.root.join("corrupt").join(format!("c.{place}{}.{}.{}.nbt", pos.x, pos.z, now()));
                let saved = fs::create_dir_all(self.root.join("corrupt")).and_then(|()| fs::write(&kept, &raw));
                let note = match saved {
                    Ok(()) => format!("Raw data is in {}", kept.display()),
                    Err(e) => format!("Raw data could not be backed up: {e}"),
                };
                Loaded::Damaged(format!("Chunk {},{}: {e}. {note}", pos.x, pos.z))
            }
        }
    }

    /// Packs and writes a chunk. Runs on background threads.
    pub fn save_chunk(&self, data: &GameData, chunk: &Chunk, tick: i64) -> io::Result<()> {
        let mut raw = Vec::with_capacity(64 * 1024);
        Nbt::Compound(chunk_to_nbt(data, chunk, tick)).write_named("", &mut raw);
        let mut encoder = ZlibEncoder::new(Vec::with_capacity(16 * 1024), Compression::new(4));
        encoder.write_all(&raw)?;
        self.regions[chunk.dim as usize].write(chunk.pos, &encoder.finish()?)
    }

    pub fn sync(&self) -> io::Result<()> {
        self.regions.iter().try_for_each(Regions::sync)
    }

    fn player_path(&self, id: Uuid) -> PathBuf {
        self.root.join(format!("players/data/{id}.dat"))
    }

    pub fn load_player(&self, id: Uuid) -> io::Result<Option<Compound>> {
        read_compressed(&self.player_path(id))
    }

    pub fn save_player(&self, id: Uuid, tag: Compound) -> io::Result<()> {
        write_compressed(&self.player_path(id), tag, true)
    }

    /// Content of a map. The counter for new ones is the file `last_id`.
    pub fn load_map(&self, name: &str) -> io::Result<Option<Compound>> {
        let file = read_compressed(&self.root.join(format!("data/minecraft/maps/{name}.dat")))?;
        Ok(file.and_then(|mut file| match file.0.iter_mut().find(|(key, _)| key == "data") {
            Some((_, Nbt::Compound(content))) => Some(std::mem::take(content)),
            _ => None,
        }))
    }

    pub fn save_map(&self, data: &GameData, name: &str, content: Compound) -> io::Result<()> {
        let dir = self.root.join("data/minecraft/maps");
        fs::create_dir_all(&dir)?;
        let file = Compound::new().with("DataVersion", data.data_version).with("data", content);
        write_compressed(&dir.join(format!("{name}.dat")), file, false)
    }

    /// Folder of the world
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Storage of the commands: names and their content
    pub fn load_stash(&self) -> io::Result<Vec<(String, Compound)>> {
        let mut out = Vec::new();
        let folders = match fs::read_dir(self.root.join("data")) {
            Ok(folders) => folders,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e),
        };
        for folder in folders {
            let folder = folder?;
            let Some(file) = read_compressed(&folder.path().join("command_storage.dat"))? else { continue };
            let space = folder.file_name();
            let contents = file.compound("data").and_then(|data| data.compound("contents"));
            for (name, content) in contents.into_iter().flat_map(|all| &all.0) {
                if let Nbt::Compound(content) = content {
                    out.push((format!("{}:{name}", space.to_string_lossy()), content.clone()));
                }
            }
        }
        Ok(out)
    }

    /// Replaces everything in the storage of one namespace.
    pub fn save_stash(&self, data: &GameData, space: &str, contents: Compound) -> io::Result<()> {
        let dir = self.root.join("data").join(space);
        fs::create_dir_all(&dir)?;
        let content = Compound::new().with("contents", contents);
        let file = Compound::new().with("DataVersion", data.data_version).with("data", content);
        write_compressed(&dir.join("command_storage.dat"), file, false)
    }

    /// Stopwatches with the milliseconds they have been running for
    pub fn load_watches(&self) -> io::Result<Compound> {
        let file = read_compressed(&self.record_path("stopwatches"))?.unwrap_or_default();
        let watches = file.compound("data").and_then(|data| data.compound("stopwatches"));
        Ok(watches.cloned().unwrap_or_default())
    }

    pub fn save_watches(&self, data: &GameData, watches: Compound) -> io::Result<()> {
        fs::create_dir_all(self.root.join("data/minecraft"))?;
        let content = Compound::new().with("stopwatches", watches);
        let file = Compound::new().with("DataVersion", data.data_version).with("data", content);
        write_compressed(&self.record_path("stopwatches"), file, false)
    }

    /// Bars at the top of the screen that commands have made, by name
    pub fn load_bars(&self) -> io::Result<Compound> {
        let file = read_compressed(&self.record_path("custom_boss_events"))?.unwrap_or_default();
        Ok(file.compound("data").cloned().unwrap_or_default())
    }

    pub fn save_bars(&self, data: &GameData, bars: Compound) -> io::Result<()> {
        fs::create_dir_all(self.root.join("data/minecraft"))?;
        let file = Compound::new().with("DataVersion", data.data_version).with("data", bars);
        write_compressed(&self.record_path("custom_boss_events"), file, false)
    }

    fn record_path(&self, name: &str) -> PathBuf {
        self.root.join(format!("data/minecraft/{name}.dat"))
    }

    /// `None` if the world does not exist yet.
    pub fn load_records(&self) -> io::Result<Option<Records>> {
        let Some(level) = read_compressed(&self.root.join("level.dat"))? else { return Ok(None) };
        let level = level.compound("Data").cloned().ok_or_else(|| io::Error::other("level.dat is incomplete"))?;
        let read = |name: &str| Ok::<_, io::Error>(read_compressed(&self.record_path(name))?.unwrap_or_default());
        Ok(Some(Records {
            level,
            rules: read("game_rules")?,
            weather: read("weather")?,
            clocks: read("world_clocks")?,
            scoreboard: read("scoreboard")?,
            generator: read(GENERATOR)?,
        }))
    }

    pub fn save_records(&self, records: Records) -> io::Result<()> {
        fs::create_dir_all(self.root.join("data/minecraft"))?;
        if !self.record_path(GENERATOR).exists() {
            write_compressed(&self.record_path(GENERATOR), records.generator, false)?;
        }
        write_compressed(&self.record_path("game_rules"), records.rules, false)?;
        write_compressed(&self.record_path("weather"), records.weather, false)?;
        write_compressed(&self.record_path("world_clocks"), records.clocks, false)?;
        write_compressed(&self.record_path("scoreboard"), records.scoreboard, false)?;
        // Last, because the world only counts as existing with this file.
        write_compressed(&self.root.join("level.dat"), Compound::new().with("Data", records.level), true)
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn read_compressed(path: &Path) -> io::Result<Option<Compound>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut raw = Vec::new();
    GzDecoder::new(file).take(64 << 20).read_to_end(&mut raw)?;
    match Nbt::read_named(&mut Reader::new(&raw)) {
        Ok(Nbt::Compound(tag)) => Ok(Some(tag)),
        Ok(_) => Err(io::Error::other(format!("{}: root is not a compound", path.display()))),
        Err(e) => Err(io::Error::other(format!("{}: {e}", path.display()))),
    }
}

/// Writes via a side file, with `backup` the previous state stays as `_old`.
fn write_compressed(path: &Path, tag: Compound, backup: bool) -> io::Result<()> {
    let mut raw = Vec::new();
    Nbt::Compound(tag).write_named("", &mut raw);
    let temporary = path.with_extension("dat_new");
    let mut out = GzEncoder::new(File::create(&temporary)?, Compression::new(6));
    out.write_all(&raw)?;
    out.finish()?.sync_data()?;
    if backup && path.exists() {
        fs::copy(path, path.with_extension("dat_old"))?;
    }
    fs::rename(temporary, path)
}

/// Saved form of a block state
pub fn state_to_nbt(data: &GameData, state: u16) -> Nbt {
    let block = data.block(state);
    if state == block.default_state {
        return Nbt::from(&*block.name);
    }
    let mut props = Compound::new();
    for p in &block.props {
        props.put(&p.name, data.prop(state, &p.name).unwrap_or_default());
    }
    Compound::new().with("id", &*block.name).with("properties", props).into()
}

pub fn state_from_nbt(data: &GameData, tag: &Nbt) -> Option<u16> {
    let (name, props) = match tag {
        Nbt::String(name) => (name.as_str(), None),
        Nbt::Compound(c) => (
            c.string("id").or_else(|| c.string("Name"))?,
            c.compound("properties").or_else(|| c.compound("Properties")),
        ),
        _ => return None,
    };
    let name = RENAMED.iter().find(|(old, _)| *old == name).map_or(name, |(_, new)| new);
    let block = &data.blocks[usize::from(data.block_id(name)?)];
    Some(props.into_iter().flat_map(|p| &p.0).fold(block.default_state, |state, (key, value)| match value {
        Nbt::String(value) => data.with(state, key, value),
        _ => state,
    }))
}

fn blocks_to_nbt(data: &GameData, blocks: &BlockStorage) -> Compound {
    let (palette, words): (Vec<u16>, Vec<i64>) = match blocks {
        BlockStorage::Single(state) => return Compound::new().with("palette", vec![state_to_nbt(data, *state)]),
        BlockStorage::Paletted { palette, data, .. } => (palette.clone(), data.iter().map(|w| *w as i64).collect()),
        BlockStorage::Direct(_) => {
            let mut states = [0u16; VOLUME];
            blocks.unpack(&mut states);
            let mut palette: Vec<u16> = Vec::new();
            let mut lookup = rustc_hash::FxHashMap::default();
            let indices: Vec<u64> = states
                .iter()
                .map(|state| {
                    *lookup.entry(*state).or_insert_with(|| {
                        palette.push(*state);
                        palette.len() as u64 - 1
                    })
                })
                .collect();
            let packed = pack_values(&indices, index_bits(palette.len(), 4));
            (palette, packed.into_iter().map(|w| w as i64).collect())
        }
    };
    let palette: Vec<Nbt> = palette.iter().map(|s| state_to_nbt(data, *s)).collect();
    Compound::new().with("palette", palette).with("data", words)
}

/// Bits per entry as readers derive them from the palette size.
fn index_bits(entries: usize, min: usize) -> usize {
    ((usize::BITS - entries.saturating_sub(1).leading_zeros()) as usize).max(min)
}

fn blocks_from_nbt(data: &GameData, tag: &Compound) -> Result<Box<[u16; VOLUME]>, String> {
    let palette = tag.list("palette").ok_or("Block palette missing")?;
    let states: Vec<u16> = palette
        .iter()
        // Unknown blocks become air instead of discarding the whole chunk.
        .map(|entry| state_from_nbt(data, entry).unwrap_or(0))
        .collect();
    let mut out = Box::new([states.first().copied().unwrap_or(0); VOLUME]);
    if states.len() > 1 {
        let words = tag.long_array("data").ok_or("Block data missing")?;
        let indices = unpack_values(words, index_bits(states.len(), 4), VOLUME).ok_or("Block data too short")?;
        for (slot, index) in out.iter_mut().zip(indices) {
            *slot = *states.get(index as usize).ok_or("Block index outside the palette")?;
        }
    }
    Ok(out)
}

fn biomes_to_nbt(data: &GameData, biomes: &BiomeStorage) -> Compound {
    let name = |id: u8| Nbt::from(data.registry_name(BIOMES, i32::from(id)).unwrap_or("minecraft:plains"));
    match biomes {
        BiomeStorage::Single(id) => Compound::new().with("palette", vec![name(*id)]),
        BiomeStorage::Mixed(cells) => {
            let mut palette: Vec<u8> = Vec::new();
            let indices = cells.map(|cell| match palette.iter().position(|p| *p == cell) {
                Some(i) => i as u64,
                None => {
                    palette.push(cell);
                    palette.len() as u64 - 1
                }
            });
            let words: Vec<i64> =
                pack_values(&indices, index_bits(palette.len(), 1)).into_iter().map(|w| w as i64).collect();
            Compound::new().with("palette", palette.into_iter().map(name).collect::<Vec<_>>()).with("data", words)
        }
    }
}

fn biomes_from_nbt(data: &GameData, tag: Option<&Compound>) -> Result<BiomeStorage, String> {
    let plains = data.registry_id(BIOMES, "minecraft:plains").unwrap_or(0);
    let Some(tag) = tag else { return Ok(BiomeStorage::Single(plains as u8)) };
    let ids: Vec<u8> = tag
        .list("palette")
        .unwrap_or_default()
        .iter()
        .map(|entry| match entry {
            Nbt::String(name) => data.registry_id(BIOMES, name).unwrap_or(plains) as u8,
            _ => plains as u8,
        })
        .collect();
    if ids.len() <= 1 {
        return Ok(BiomeStorage::Single(ids.first().copied().unwrap_or(plains as u8)));
    }
    let words = tag.long_array("data").ok_or("Biome data missing")?;
    let indices = unpack_values(words, index_bits(ids.len(), 1), 64).ok_or("Biome data too short")?;
    let mut cells = [0u8; 64];
    for (cell, index) in cells.iter_mut().zip(indices) {
        *cell = *ids.get(index as usize).ok_or("Biome index outside the palette")?;
    }
    Ok(BiomeStorage::from_array(cells))
}

fn light_to_nbt(section: &LightSection) -> Option<Vec<u8>> {
    match section {
        LightSection::Dark => None,
        LightSection::Full => Some(vec![0xFF; 2048]),
        LightSection::Data(data) => Some(data.to_vec()),
    }
}

fn light_from_nbt(tag: &Compound, key: &str) -> LightSection {
    match tag.byte_array(key).and_then(|raw| <[u8; 2048]>::try_from(raw).ok()) {
        Some(data) => LightSection::from_array(Box::new(data)),
        None => LightSection::Dark,
    }
}

pub fn chunk_to_nbt(data: &GameData, chunk: &Chunk, tick: i64) -> Compound {
    let bottom = MIN_Y >> 4;
    let range = chunk.dim.sections();
    let mut sections: Vec<Nbt> = Vec::with_capacity(SECTIONS + 2);
    for i in range.start..range.end + 2 {
        let mut tag = Compound::new().with("Y", (bottom - 1 + i as i32) as i8);
        if let Some(section) = i.checked_sub(1).filter(|i| range.contains(i)).and_then(|i| chunk.sections.get(i)) {
            tag.put("block_states", blocks_to_nbt(data, &section.blocks));
            tag.put("biomes", biomes_to_nbt(data, &section.biomes));
        }
        if chunk.lit {
            for (key, light) in [("SkyLight", &chunk.light.sky[i]), ("BlockLight", &chunk.light.block[i])] {
                if let Some(raw) = light_to_nbt(light) {
                    tag.put(key, raw);
                }
            }
        }
        // Edge sections without light carry no information.
        if tag.0.len() > 1 {
            sections.push(tag.into());
        }
    }

    let map = |values: &[u16; 256]| -> Vec<i64> {
        pack_values(&relative(values, chunk.dim), 9).into_iter().map(|w| w as i64).collect()
    };
    let heights = Compound::new()
        .with("WORLD_SURFACE", map(&chunk.heights.surface))
        .with("MOTION_BLOCKING", map(&chunk.heights.motion))
        .with("MOTION_BLOCKING_NO_LEAVES", map(&chunk.heights.motion_no_leaves));

    let entities: Vec<Nbt> = chunk
        .block_entities
        .iter()
        .filter_map(|(key, entity)| {
            let pos = chunk.entity_pos(*key);
            let kind = data.block(chunk.get(pos.x, pos.y, pos.z)).block_entity;
            let id = data.registry_name("minecraft:block_entity_type", kind)?;
            let mut tag = Compound::new().with("id", id).with("x", pos.x).with("y", pos.y).with("z", pos.z);
            tag.put("keepPacked", false);
            for (key, value) in entity.to_nbt().0 {
                tag.put(&key, value);
            }
            Some(tag.into())
        })
        .collect();

    let mut out = Compound::new()
        .with("DataVersion", data.data_version)
        .with("xPos", chunk.pos.x)
        .with("yPos", chunk.dim.min_y() >> 4)
        .with("zPos", chunk.pos.z)
        .with("Status", "minecraft:full")
        .with("LastUpdate", tick)
        .with("isLightOn", chunk.lit)
        .with("sections", sections)
        .with("Heightmaps", heights)
        .with("block_entities", entities);
    for (key, value) in chunk.extra.iter().flat_map(|e| &e.0) {
        out.put(key, value.clone());
    }
    out
}

/// `Ok(None)` for unfinished chunks that have to be generated again.
pub fn chunk_from_nbt(data: &GameData, tag: &Compound, dim: Dim, pos: ChunkPos) -> Result<Option<Chunk>, String> {
    let version = tag.int("DataVersion").unwrap_or(0);
    if version < MIN_DATA_VERSION {
        return Err(format!("Data version {version} is too old, update the world with Minecraft 1.18+ first"));
    }
    if tag.string("Status").is_some_and(|status| short(status) != "full") {
        return Ok(None);
    }
    if (tag.int("xPos"), tag.int("zPos")) != (Some(i64::from(pos.x)), Some(i64::from(pos.z))) {
        return Err("Chunk is in the wrong place in the file".into());
    }
    let mut chunk = Chunk::empty(pos, 0).within(dim);
    for section in tag.list("sections").ok_or("Sections missing")?.iter().filter_map(Nbt::as_compound) {
        let y = section.int("Y").ok_or("Section without a height")?;
        let index = y - i64::from(MIN_Y >> 4) + 1;
        let Ok(index) = usize::try_from(index) else { continue };
        if index >= SECTIONS + 2 {
            continue;
        }
        chunk.light.sky[index] = light_from_nbt(section, "SkyLight");
        chunk.light.block[index] = light_from_nbt(section, "BlockLight");
        if let Some(slot) = index.checked_sub(1).and_then(|i| chunk.sections.get_mut(i)) {
            let biomes = biomes_from_nbt(data, section.compound("biomes"))?;
            *slot = Arc::new(match section.compound("block_states") {
                Some(blocks) => Section::from_states(data, &*blocks_from_nbt(data, blocks)?, biomes),
                None => Section::empty(biomes),
            });
        }
    }
    chunk.rebuild_heights(data);
    // Other servers omit sections above the terrain, there is open sky there.
    chunk.lit = tag.int("isLightOn").unwrap_or(0) != 0;
    let top = chunk.sections.iter().rposition(|s| s.non_air > 0).map_or(0, |i| i + 1);
    let open = if dim.has_sky() { top + 1 } else { SECTIONS + 2 };
    for section in &mut chunk.light.sky[open..] {
        if matches!(section, LightSection::Dark) {
            *section = LightSection::Full;
        }
    }

    for entity in tag.list("block_entities").unwrap_or_default().iter().filter_map(Nbt::as_compound) {
        let (Some(x), Some(y), Some(z)) = (entity.int("x"), entity.int("y"), entity.int("z")) else { continue };
        let at = BlockPos::new(x as i32, y as i32, z as i32);
        if ChunkPos::of(at) != pos || !dim.holds(at.y) {
            continue;
        }
        let block = data.block(chunk.get(at.x, at.y, at.z));
        if block.block_entity < 0 {
            continue;
        }
        let mut content = entity.clone();
        content.0.retain(|(key, _)| !matches!(key.as_str(), "id" | "x" | "y" | "z" | "keepPacked"));
        chunk.block_entities.insert(Chunk::entity_key(at), BlockEntity::from_nbt(block.short_name(), content));
    }

    let mut extra = Compound::new();
    const KEPT: [&str; 7] = [
        "structures",
        "InhabitedTime",
        "blending_data",
        "block_ticks",
        "fluid_ticks",
        "PostProcessing",
        "rustcraft_entities",
    ];
    for key in KEPT {
        if let Some(value) = tag.get(key) {
            extra.put(key, value.clone());
        }
    }
    chunk.extra = (!extra.is_empty()).then(|| Arc::new(extra));
    Ok(Some(chunk))
}
