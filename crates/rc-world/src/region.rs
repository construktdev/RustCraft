//! Regionsdateien (`.mca`): je 32x32 Chunks in 4-KiB-Sektoren.
//!
//! Neue Daten landen immer in freien Sektoren, erst danach zeigt der Dateikopf auf
//! sie. Ein Absturz mitten im Schreiben laesst dadurch den alten Stand intakt.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::read::{GzDecoder, ZlibDecoder};
use parking_lot::Mutex;

use crate::chunk::ChunkPos;

const SECTOR: usize = 4096;
const HEADER_SECTORS: usize = 2;
const MAX_SECTORS: usize = 255;
const MAX_OPEN: usize = 128;
/// Obergrenze fuer entpackte Chunks, schuetzt vor manipulierten Dateien.
const MAX_CHUNK_BYTES: u64 = 256 << 20;

const GZIP: u8 = 1;
const ZLIB: u8 = 2;
const PLAIN: u8 = 3;
const EXTERNAL: u8 = 0x80;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

struct RegionFile {
    file: File,
    /// Sektoranfang << 8 | Sektorzahl
    locations: Vec<u32>,
    used: Vec<bool>,
}

impl RegionFile {
    fn open(path: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        let mut header = Vec::with_capacity(SECTOR * HEADER_SECTORS);
        (&mut file).take((SECTOR * HEADER_SECTORS) as u64).read_to_end(&mut header)?;
        if header.len() < SECTOR * HEADER_SECTORS {
            // Neue oder abgeschnittene Datei: Kopf auf volle Groesse bringen.
            header.resize(SECTOR * HEADER_SECTORS, 0);
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&header)?;
        }
        let locations: Vec<u32> = header[..SECTOR].as_chunks::<4>().0.iter().map(|b| u32::from_be_bytes(*b)).collect();
        let sectors = file.metadata()?.len().div_ceil(SECTOR as u64) as usize;
        let mut used = vec![false; sectors.max(HEADER_SECTORS)];
        used[..HEADER_SECTORS].fill(true);
        for location in &locations {
            for sector in Self::sectors(*location) {
                if let Some(slot) = used.get_mut(sector) {
                    *slot = true;
                }
            }
        }
        Ok(Self { file, locations, used })
    }

    fn sectors(location: u32) -> std::ops::Range<usize> {
        let start = (location >> 8) as usize;
        start..start + (location & 0xFF) as usize
    }

    fn slot(pos: ChunkPos) -> usize {
        ((pos.z & 31) << 5 | pos.x & 31) as usize
    }

    /// Verfahren und Rohdaten, `None` wenn der Chunk nie gespeichert wurde.
    fn read(&mut self, pos: ChunkPos) -> io::Result<Option<(u8, Vec<u8>)>> {
        let sectors = Self::sectors(self.locations[Self::slot(pos)]);
        if sectors.is_empty() {
            return Ok(None);
        }
        if sectors.start < HEADER_SECTORS {
            return Err(invalid("Chunk zeigt in den Dateikopf"));
        }
        self.file.seek(SeekFrom::Start((sectors.start * SECTOR) as u64))?;
        let mut head = [0u8; 5];
        self.file.read_exact(&mut head)?;
        let length = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        if length == 0 || length + 4 > sectors.len() * SECTOR {
            return Err(invalid(format!("Chunklaenge {length} passt nicht zu {} Sektoren", sectors.len())));
        }
        let mut data = vec![0; length - 1];
        self.file.read_exact(&mut data)?;
        Ok(Some((head[4], data)))
    }

    fn write(&mut self, pos: ChunkPos, kind: u8, data: &[u8]) -> io::Result<()> {
        let needed = (data.len() + 5).div_ceil(SECTOR);
        debug_assert!(needed <= MAX_SECTORS);
        let start = self.find_free(needed);
        let mut block = Vec::with_capacity(needed * SECTOR);
        block.extend_from_slice(&(data.len() as u32 + 1).to_be_bytes());
        block.push(kind);
        block.extend_from_slice(data);
        block.resize(needed * SECTOR, 0);
        self.file.seek(SeekFrom::Start((start * SECTOR) as u64))?;
        self.file.write_all(&block)?;

        let slot = Self::slot(pos);
        let location = (start as u32) << 8 | needed as u32;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as u32);
        self.file.seek(SeekFrom::Start((SECTOR + slot * 4) as u64))?;
        self.file.write_all(&now.to_be_bytes())?;
        self.file.seek(SeekFrom::Start((slot * 4) as u64))?;
        self.file.write_all(&location.to_be_bytes())?;

        let old = std::mem::replace(&mut self.locations[slot], location);
        if self.used.len() < start + needed {
            self.used.resize(start + needed, false);
        }
        self.used[start..start + needed].fill(true);
        for sector in Self::sectors(old).filter(|s| *s >= HEADER_SECTORS) {
            // Beschaedigte Dateien koennen Sektoren doppelt vergeben haben.
            let shared = self.locations.iter().any(|l| Self::sectors(*l).contains(&sector));
            if !shared && let Some(slot) = self.used.get_mut(sector) {
                *slot = false;
            }
        }
        Ok(())
    }

    fn find_free(&self, needed: usize) -> usize {
        let mut run = 0;
        for (i, used) in self.used.iter().enumerate() {
            run = if *used { 0 } else { run + 1 };
            if run == needed {
                return i + 1 - needed;
            }
        }
        self.used.len() - run
    }
}

type Shared = Arc<Mutex<RegionFile>>;

/// Alle Regionsdateien einer Dimension. Aus mehreren Faeden nutzbar, gesperrt wird
/// nur je Datei.
pub struct Regions {
    dir: PathBuf,
    open: Mutex<HashMap<(i32, i32), Shared>>,
}

impl Regions {
    pub fn new(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self { dir, open: Mutex::default() })
    }

    fn file(&self, pos: ChunkPos, create: bool) -> io::Result<Option<Arc<Mutex<RegionFile>>>> {
        let key = (pos.x >> 5, pos.z >> 5);
        let mut open = self.open.lock();
        if let Some(file) = open.get(&key) {
            return Ok(Some(file.clone()));
        }
        let path = self.dir.join(format!("r.{}.{}.mca", key.0, key.1));
        if !create && !path.exists() {
            return Ok(None);
        }
        if open.len() >= MAX_OPEN {
            // Nur unbenutzte Dateien schliessen: zwei Kopien desselben Kopfes wuerden
            // sich gegenseitig ueberschreiben.
            open.retain(|_, file| Arc::strong_count(file) > 1);
        }
        let file = Arc::new(Mutex::new(RegionFile::open(&path)?));
        open.insert(key, file.clone());
        Ok(Some(file))
    }

    fn external(&self, pos: ChunkPos) -> PathBuf {
        self.dir.join(format!("c.{}.{}.mcc", pos.x, pos.z))
    }

    /// Liest einen Chunk und entpackt ihn.
    pub fn read(&self, pos: ChunkPos) -> io::Result<Option<Vec<u8>>> {
        let Some(file) = self.file(pos, false)? else { return Ok(None) };
        let Some((mut kind, mut data)) = file.lock().read(pos)? else { return Ok(None) };
        if kind & EXTERNAL != 0 {
            kind &= !EXTERNAL;
            data = fs::read(self.external(pos))?;
        }
        let mut out = Vec::with_capacity(data.len() * 8);
        match kind {
            GZIP => GzDecoder::new(&*data).take(MAX_CHUNK_BYTES).read_to_end(&mut out)?,
            ZLIB => ZlibDecoder::new(&*data).take(MAX_CHUNK_BYTES).read_to_end(&mut out)?,
            PLAIN => return Ok(Some(data)),
            other => return Err(invalid(format!("Kompressionsverfahren {other} wird nicht unterstuetzt"))),
        };
        Ok(Some(out))
    }

    /// Schreibt bereits mit zlib gepackte Daten.
    pub fn write(&self, pos: ChunkPos, compressed: &[u8]) -> io::Result<()> {
        let file = self.file(pos, true)?.ok_or_else(|| invalid("Regionsdatei nicht verfuegbar"))?;
        let external = self.external(pos);
        if compressed.len() + 5 > MAX_SECTORS * SECTOR {
            let temporary = external.with_extension("tmp");
            fs::write(&temporary, compressed)?;
            let mut file = file.lock();
            fs::rename(&temporary, &external)?;
            return file.write(pos, ZLIB | EXTERNAL, &[]);
        }
        let mut file = file.lock();
        file.write(pos, ZLIB, compressed)?;
        if external.exists() {
            fs::remove_file(external)?;
        }
        Ok(())
    }

    /// Erzwingt das Schreiben aller Puffer auf den Datentraeger.
    pub fn sync(&self) -> io::Result<()> {
        let files: Vec<_> = self.open.lock().values().cloned().collect();
        files.iter().try_for_each(|file| file.lock().file.sync_data())
    }
}
