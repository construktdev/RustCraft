//! Speichern und Laden von Welt, Chunks und Spielern im ueblichen Java-Edition-Format.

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

use crate::chunk::{BlockEntity, Chunk, ChunkPos, HEIGHT, LightSection, MIN_Y, SECTIONS, Section};
use crate::palette::{BiomeStorage, BlockStorage, VOLUME, pack_values, unpack_values};
use crate::region::Regions;

/// Aelteste Datenversion mit dem heutigen Sektionsaufbau (1.18).
const MIN_DATA_VERSION: i64 = 2860;
const BIOMES: &str = "minecraft:worldgen/biome";

/// Umbenannte Bloecke aus aelteren Welten.
const RENAMED: [(&str, &str); 2] =
    [("minecraft:grass", "minecraft:short_grass"), ("minecraft:chain", "minecraft:iron_chain")];

/// Was ueber die Welt als Ganzes gespeichert ist. Das Spiel verteilt es seit 26.1 auf
/// `level.dat` und eigene Dateien in `data/minecraft`.
#[derive(Clone, Default)]
pub struct Records {
    pub level: Compound,
    pub rules: Compound,
    pub weather: Compound,
    pub clocks: Compound,
    /// Startwert und Generatoren aller Dimensionen. Steht mit der Entstehung der Welt
    /// fest, eine vorhandene Datei bleibt daher unberuehrt.
    pub generator: Compound,
}

const GENERATOR: &str = "world_gen_settings";

pub struct Storage {
    root: PathBuf,
    regions: Regions,
    /// Haelt die Sperre, solange der Server laeuft.
    _lock: File,
}

/// Ergebnis eines Ladeversuchs.
pub enum Loaded {
    Chunk(Box<Chunk>),
    /// Noch nie erzeugt oder von einem anderen Server unfertig abgelegt
    Missing,
    /// Unlesbar. Die Rohdaten wurden beiseitegelegt, bevor etwas sie ueberschreibt.
    Damaged(String),
}

impl Storage {
    pub fn open(root: &Path) -> io::Result<Self> {
        // Vor 26.1 lagen die Chunks der Oberwelt direkt im Weltordner. Ohne Hinweis
        // entstuende daneben eine leere Welt.
        if root.join("region").is_dir() && !root.join("dimensions/minecraft/overworld/region").is_dir() {
            return Err(io::Error::other(
                "Sie hat noch den Aufbau von vor 26.1. Oeffne sie einmal mit Minecraft 26.3, das stellt sie um",
            ));
        }
        fs::create_dir_all(root.join("players/data"))?;
        let mut lock = File::options().write(true).create(true).truncate(false).open(root.join("session.lock"))?;
        lock.try_lock().map_err(|_| {
            io::Error::other(format!("Die Welt {} ist bereits in einem anderen Programm geoeffnet", root.display()))
        })?;
        lock.set_len(0)?;
        lock.write_all("\u{2603}".as_bytes())?;
        let regions = Regions::new(root.join("dimensions/minecraft/overworld/region"))?;
        Ok(Self { root: root.to_owned(), regions, _lock: lock })
    }

    pub fn load_chunk(&self, data: &GameData, pos: ChunkPos) -> Loaded {
        let raw = match self.regions.read(pos) {
            Ok(Some(raw)) => raw,
            Ok(None) => return Loaded::Missing,
            Err(e) => return Loaded::Damaged(format!("Chunk {},{}: {e}", pos.x, pos.z)),
        };
        let parsed = Nbt::read_named(&mut Reader::new(&raw)).map_err(|e| e.to_string());
        let result = parsed.and_then(|nbt| match &nbt {
            Nbt::Compound(tag) => chunk_from_nbt(data, tag, pos),
            _ => Err("Wurzel ist kein Verbund".into()),
        });
        match result {
            Ok(Some(chunk)) => Loaded::Chunk(Box::new(chunk)),
            Ok(None) => Loaded::Missing,
            Err(e) => {
                let kept = self.root.join("corrupt").join(format!("c.{}.{}.{}.nbt", pos.x, pos.z, now()));
                let saved = fs::create_dir_all(self.root.join("corrupt")).and_then(|()| fs::write(&kept, &raw));
                let note = match saved {
                    Ok(()) => format!("Rohdaten liegen in {}", kept.display()),
                    Err(e) => format!("Rohdaten konnten nicht gesichert werden: {e}"),
                };
                Loaded::Damaged(format!("Chunk {},{}: {e}. {note}", pos.x, pos.z))
            }
        }
    }

    /// Packt und schreibt einen Chunk. Laeuft auf Hintergrundfaeden.
    pub fn save_chunk(&self, data: &GameData, chunk: &Chunk, tick: i64) -> io::Result<()> {
        let mut raw = Vec::with_capacity(64 * 1024);
        Nbt::Compound(chunk_to_nbt(data, chunk, tick)).write_named("", &mut raw);
        let mut encoder = ZlibEncoder::new(Vec::with_capacity(16 * 1024), Compression::new(4));
        encoder.write_all(&raw)?;
        self.regions.write(chunk.pos, &encoder.finish()?)
    }

    pub fn sync(&self) -> io::Result<()> {
        self.regions.sync()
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

    fn record_path(&self, name: &str) -> PathBuf {
        self.root.join(format!("data/minecraft/{name}.dat"))
    }

    /// `None`, wenn es die Welt noch nicht gibt.
    pub fn load_records(&self) -> io::Result<Option<Records>> {
        let Some(level) = read_compressed(&self.root.join("level.dat"))? else { return Ok(None) };
        let level = level.compound("Data").cloned().ok_or_else(|| io::Error::other("level.dat ist unvollstaendig"))?;
        let read = |name: &str| Ok::<_, io::Error>(read_compressed(&self.record_path(name))?.unwrap_or_default());
        Ok(Some(Records {
            level,
            rules: read("game_rules")?,
            weather: read("weather")?,
            clocks: read("world_clocks")?,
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
        // Zuletzt, denn erst mit dieser Datei gilt die Welt als vorhanden.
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
        Ok(_) => Err(io::Error::other(format!("{}: Wurzel ist kein Verbund", path.display()))),
        Err(e) => Err(io::Error::other(format!("{}: {e}", path.display()))),
    }
}

/// Schreibt ueber eine Nebendatei, mit `backup` bleibt der vorherige Stand als `_old`.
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

fn state_to_nbt(data: &GameData, state: u16) -> Nbt {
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

fn state_from_nbt(data: &GameData, tag: &Nbt) -> Option<u16> {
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

/// Bits je Eintrag, wie sie Leser aus der Palettengroesse ableiten.
fn index_bits(entries: usize, min: usize) -> usize {
    ((usize::BITS - entries.saturating_sub(1).leading_zeros()) as usize).max(min)
}

fn blocks_from_nbt(data: &GameData, tag: &Compound) -> Result<Box<[u16; VOLUME]>, String> {
    let palette = tag.list("palette").ok_or("Blockpalette fehlt")?;
    let states: Vec<u16> = palette
        .iter()
        // Unbekannte Bloecke werden zu Luft, statt den ganzen Chunk zu verwerfen.
        .map(|entry| state_from_nbt(data, entry).unwrap_or(0))
        .collect();
    let mut out = Box::new([states.first().copied().unwrap_or(0); VOLUME]);
    if states.len() > 1 {
        let words = tag.long_array("data").ok_or("Blockdaten fehlen")?;
        let indices = unpack_values(words, index_bits(states.len(), 4), VOLUME).ok_or("Blockdaten zu kurz")?;
        for (slot, index) in out.iter_mut().zip(indices) {
            *slot = *states.get(index as usize).ok_or("Blockindex ausserhalb der Palette")?;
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
    let words = tag.long_array("data").ok_or("Biomdaten fehlen")?;
    let indices = unpack_values(words, index_bits(ids.len(), 1), 64).ok_or("Biomdaten zu kurz")?;
    let mut cells = [0u8; 64];
    for (cell, index) in cells.iter_mut().zip(indices) {
        *cell = *ids.get(index as usize).ok_or("Biomindex ausserhalb der Palette")?;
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
    let mut sections: Vec<Nbt> = Vec::with_capacity(SECTIONS + 2);
    for i in 0..SECTIONS + 2 {
        let mut tag = Compound::new().with("Y", (bottom - 1 + i as i32) as i8);
        if let Some(section) = i.checked_sub(1).and_then(|i| chunk.sections.get(i)) {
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
        // Randsektionen ohne Licht tragen keine Information.
        if tag.0.len() > 1 {
            sections.push(tag.into());
        }
    }

    let map = |values: &[u16; 256]| -> Vec<i64> {
        pack_values(&values.map(u64::from), 9).into_iter().map(|w| w as i64).collect()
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
        .with("yPos", bottom)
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

/// `Ok(None)` bei unfertigen Chunks, die neu erzeugt werden muessen.
pub fn chunk_from_nbt(data: &GameData, tag: &Compound, pos: ChunkPos) -> Result<Option<Chunk>, String> {
    let version = tag.int("DataVersion").unwrap_or(0);
    if version < MIN_DATA_VERSION {
        return Err(format!("Datenversion {version} ist zu alt, die Welt zuerst mit Minecraft 1.18+ aktualisieren"));
    }
    if tag.string("Status").is_some_and(|status| short(status) != "full") {
        return Ok(None);
    }
    if (tag.int("xPos"), tag.int("zPos")) != (Some(i64::from(pos.x)), Some(i64::from(pos.z))) {
        return Err("Chunk liegt an falscher Stelle in der Datei".into());
    }
    let mut chunk = Chunk::empty(pos, 0);
    for section in tag.list("sections").ok_or("Sektionen fehlen")?.iter().filter_map(Nbt::as_compound) {
        let y = section.int("Y").ok_or("Sektion ohne Hoehe")?;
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
    // Andere Server lassen Sektionen ueber dem Gelaende weg, dort ist offener Himmel.
    chunk.lit = tag.int("isLightOn").unwrap_or(0) != 0;
    let top = chunk.sections.iter().rposition(|s| s.non_air > 0).map_or(0, |i| i + 1);
    for section in &mut chunk.light.sky[top + 1..] {
        if matches!(section, LightSection::Dark) {
            *section = LightSection::Full;
        }
    }

    for entity in tag.list("block_entities").unwrap_or_default().iter().filter_map(Nbt::as_compound) {
        let (Some(x), Some(y), Some(z)) = (entity.int("x"), entity.int("y"), entity.int("z")) else { continue };
        let at = BlockPos::new(x as i32, y as i32, z as i32);
        if ChunkPos::of(at) != pos || !(MIN_Y..MIN_Y + HEIGHT).contains(&at.y) {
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
    for key in ["structures", "InhabitedTime", "blending_data", "block_ticks", "fluid_ticks", "PostProcessing"] {
        if let Some(value) = tag.get(key) {
            extra.put(key, value.clone());
        }
    }
    chunk.extra = (!extra.is_empty()).then(|| Arc::new(extra));
    Ok(Some(chunk))
}
