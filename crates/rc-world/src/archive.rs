//! Reads ZIP files, as far as data packs need it.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use flate2::read::DeflateDecoder;

/// No file in a data pack is anywhere near this large.
const MAX_SIZE: u64 = 16 << 20;
const DIRECTORY: u32 = 0x0201_4b50;
const LOCAL: u32 = 0x0403_4b50;
const END: u32 = 0x0605_4b50;

struct Entry {
    name: String,
    packed: bool,
    size: u64,
    start: u64,
}

pub struct Archive {
    file: File,
    entries: Vec<Entry>,
}

fn broken() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "not a readable ZIP file")
}

fn short(raw: &[u8], at: usize) -> io::Result<u16> {
    raw.get(at..at + 2).and_then(|b| b.try_into().ok()).map(u16::from_le_bytes).ok_or_else(broken)
}

fn long(raw: &[u8], at: usize) -> io::Result<u32> {
    raw.get(at..at + 4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes).ok_or_else(broken)
}

impl Archive {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        // The directory is found through a record at the very end, only a comment may follow it.
        let tail = size.min(22 + 65_535);
        file.seek(SeekFrom::Start(size - tail))?;
        let mut raw = Vec::new();
        (&mut file).take(tail).read_to_end(&mut raw)?;
        let end = (0..raw.len().saturating_sub(21)).rev().find(|at| long(&raw, *at).is_ok_and(|sign| sign == END));
        let end = end.ok_or_else(broken)?;
        let (count, length, start) = (short(&raw, end + 10)?, long(&raw, end + 12)?, long(&raw, end + 16)?);
        if u64::from(length) + u64::from(start) > size {
            return Err(broken());
        }
        file.seek(SeekFrom::Start(u64::from(start)))?;
        raw.clear();
        (&mut file).take(u64::from(length)).read_to_end(&mut raw)?;
        let (mut entries, mut at) = (Vec::new(), 0);
        for _ in 0..count {
            if long(&raw, at)? != DIRECTORY {
                return Err(broken());
            }
            let (method, size, start) = (short(&raw, at + 10)?, long(&raw, at + 20)?, long(&raw, at + 42)?);
            let [name, extra, note] =
                [short(&raw, at + 28)?, short(&raw, at + 30)?, short(&raw, at + 32)?].map(usize::from);
            let text = raw.get(at + 46..at + 46 + name).ok_or_else(broken)?;
            if matches!(method, 0 | 8) {
                let name = String::from_utf8_lossy(text).into_owned();
                entries.push(Entry { name, packed: method == 8, size: size.into(), start: start.into() });
            }
            at += 46 + name + extra + note;
        }
        Ok(Self { file, entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn name(&self, index: usize) -> &str {
        &self.entries[index].name
    }

    pub fn read(&mut self, index: usize) -> io::Result<Vec<u8>> {
        let entry = &self.entries[index];
        self.file.seek(SeekFrom::Start(entry.start))?;
        let mut head = [0; 30];
        self.file.read_exact(&mut head)?;
        if long(&head, 0)? != LOCAL {
            return Err(broken());
        }
        let skip = i64::from(short(&head, 26)?) + i64::from(short(&head, 28)?);
        self.file.seek(SeekFrom::Current(skip))?;
        let (raw, mut out) = ((&mut self.file).take(entry.size), Vec::new());
        // One byte more shows whether something was cut off.
        if entry.packed {
            DeflateDecoder::new(raw).take(MAX_SIZE + 1).read_to_end(&mut out)?;
        } else {
            raw.take(MAX_SIZE + 1).read_to_end(&mut out)?;
        }
        if out.len() as u64 > MAX_SIZE { Err(io::Error::other("file too large")) } else { Ok(out) }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::DeflateEncoder;

    use super::*;

    #[test]
    fn packed_and_plain_files_are_read() {
        let text = b"say hello\n".repeat(50);
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(6));
        encoder.write_all(&text).unwrap();
        let packed = encoder.finish().unwrap();
        let (mut raw, mut directory) = (Vec::new(), Vec::new());
        for (name, method, content, size) in [("a/b.txt", 8u16, &packed, text.len()), ("c", 0, &text, text.len())] {
            let start = raw.len() as u32;
            let mut common = Vec::new();
            common.extend([20, 0, 0, 0]);
            common.extend(method.to_le_bytes());
            common.extend([0; 8]);
            common.extend((content.len() as u32).to_le_bytes());
            common.extend((size as u32).to_le_bytes());
            common.extend((name.len() as u16).to_le_bytes());
            common.extend([0, 0]);
            raw.extend(LOCAL.to_le_bytes());
            raw.extend(&common);
            raw.extend(name.as_bytes());
            raw.extend(content.iter());
            directory.extend(DIRECTORY.to_le_bytes());
            directory.extend([20, 0]);
            directory.extend(&common);
            directory.extend([0; 10]);
            directory.extend(start.to_le_bytes());
            directory.extend(name.as_bytes());
        }
        let start = raw.len() as u32;
        raw.extend(&directory);
        raw.extend(END.to_le_bytes());
        raw.extend([0, 0, 0, 0, 2, 0, 2, 0]);
        raw.extend((directory.len() as u32).to_le_bytes());
        raw.extend(start.to_le_bytes());
        raw.extend([3, 0]);
        raw.extend(b"end");
        let path = std::env::temp_dir().join(format!("rustcraft-archive-{}.zip", std::process::id()));
        std::fs::write(&path, &raw).unwrap();
        let mut archive = Archive::open(&path).unwrap();
        assert_eq!((archive.len(), archive.name(0), archive.name(1)), (2, "a/b.txt", "c"));
        assert_eq!((archive.read(0).unwrap(), archive.read(1).unwrap()), (text.clone(), text));
        std::fs::write(&path, &raw[..raw.len() / 2]).unwrap();
        assert!(Archive::open(&path).is_err());
        drop(archive);
        std::fs::remove_file(&path).unwrap();
    }
}
