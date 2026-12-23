//! NBT: das binaere Baumformat fuer Netzwerk und Weltdateien.

use bytes::BufMut;

use crate::buf::{DecodeError, Reader, Result};

const MAX_DEPTH: usize = 128;

#[derive(Clone, Debug, PartialEq)]
pub enum Nbt {
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    ByteArray(Vec<u8>),
    String(String),
    List(Vec<Nbt>),
    Compound(Compound),
    IntArray(Vec<i32>),
    LongArray(Vec<i64>),
}

/// Verbund mit stabiler Reihenfolge. Die Verbuende sind klein, daher ist die
/// lineare Suche schneller als eine Hashtabelle.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Compound(pub Vec<(String, Nbt)>);

impl Compound {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fuegt an oder ersetzt.
    pub fn put(&mut self, key: &str, value: impl Into<Nbt>) -> &mut Self {
        let value = value.into();
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some(entry) => entry.1 = value,
            None => self.0.push((key.to_owned(), value)),
        }
        self
    }

    pub fn with(mut self, key: &str, value: impl Into<Nbt>) -> Self {
        self.put(key, value);
        self
    }

    pub fn get(&self, key: &str) -> Option<&Nbt> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Ganzzahl beliebiger Breite.
    pub fn int(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(Nbt::as_i64)
    }

    pub fn double(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(Nbt::as_f64)
    }

    pub fn string(&self, key: &str) -> Option<&str> {
        match self.get(key) {
            Some(Nbt::String(s)) => Some(s),
            _ => None,
        }
    }

    pub fn compound(&self, key: &str) -> Option<&Compound> {
        match self.get(key) {
            Some(Nbt::Compound(c)) => Some(c),
            _ => None,
        }
    }

    pub fn list(&self, key: &str) -> Option<&[Nbt]> {
        match self.get(key) {
            Some(Nbt::List(l)) => Some(l),
            _ => None,
        }
    }

    pub fn long_array(&self, key: &str) -> Option<&[i64]> {
        match self.get(key) {
            Some(Nbt::LongArray(l)) => Some(l),
            _ => None,
        }
    }

    pub fn byte_array(&self, key: &str) -> Option<&[u8]> {
        match self.get(key) {
            Some(Nbt::ByteArray(l)) => Some(l),
            _ => None,
        }
    }
}

macro_rules! from_impl {
    ($($ty:ty => $variant:ident),* $(,)?) => {$(
        impl From<$ty> for Nbt {
            fn from(v: $ty) -> Self { Self::$variant(v) }
        }
    )*};
}

from_impl! {
    i8 => Byte, i16 => Short, i32 => Int, i64 => Long, f32 => Float, f64 => Double,
    String => String, Vec<u8> => ByteArray, Vec<Nbt> => List, Compound => Compound,
    Vec<i32> => IntArray, Vec<i64> => LongArray,
}

impl From<&str> for Nbt {
    fn from(v: &str) -> Self {
        Self::String(v.to_owned())
    }
}

impl From<bool> for Nbt {
    fn from(v: bool) -> Self {
        Self::Byte(i8::from(v))
    }
}

impl Nbt {
    pub fn type_id(&self) -> u8 {
        match self {
            Self::Byte(_) => 1,
            Self::Short(_) => 2,
            Self::Int(_) => 3,
            Self::Long(_) => 4,
            Self::Float(_) => 5,
            Self::Double(_) => 6,
            Self::ByteArray(_) => 7,
            Self::String(_) => 8,
            Self::List(_) => 9,
            Self::Compound(_) => 10,
            Self::IntArray(_) => 11,
            Self::LongArray(_) => 12,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        Some(match self {
            Self::Byte(v) => i64::from(*v),
            Self::Short(v) => i64::from(*v),
            Self::Int(v) => i64::from(*v),
            Self::Long(v) => *v,
            _ => return None,
        })
    }

    pub fn as_f64(&self) -> Option<f64> {
        Some(match self {
            Self::Float(v) => f64::from(*v),
            Self::Double(v) => *v,
            other => other.as_i64()? as f64,
        })
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_compound(&self) -> Option<&Compound> {
        match self {
            Self::Compound(c) => Some(c),
            _ => None,
        }
    }

    /// Netzwerkform: Wurzel ohne Namen.
    pub fn write_network(&self, out: &mut Vec<u8>) {
        out.put_u8(self.type_id());
        self.write_payload(out);
    }

    /// Dateiform: Wurzel mit (leerem) Namen.
    pub fn write_named(&self, name: &str, out: &mut Vec<u8>) {
        out.put_u8(self.type_id());
        write_string(name, out);
        self.write_payload(out);
    }

    fn write_payload(&self, out: &mut Vec<u8>) {
        match self {
            Self::Byte(v) => out.put_i8(*v),
            Self::Short(v) => out.put_i16(*v),
            Self::Int(v) => out.put_i32(*v),
            Self::Long(v) => out.put_i64(*v),
            Self::Float(v) => out.put_f32(*v),
            Self::Double(v) => out.put_f64(*v),
            Self::ByteArray(v) => {
                out.put_i32(v.len() as i32);
                out.put_slice(v);
            }
            Self::String(v) => write_string(v, out),
            Self::List(items) => write_list(items, out),
            Self::Compound(c) => {
                for (key, value) in &c.0 {
                    out.put_u8(value.type_id());
                    write_string(key, out);
                    value.write_payload(out);
                }
                out.put_u8(0);
            }
            Self::IntArray(v) => {
                out.put_i32(v.len() as i32);
                v.iter().for_each(|i| out.put_i32(*i));
            }
            Self::LongArray(v) => {
                out.put_i32(v.len() as i32);
                out.reserve(v.len() * 8);
                v.iter().for_each(|i| out.put_i64(*i));
            }
        }
    }

    /// Liest die Netzwerkform. `None` steht fuer ein leeres Wurzelelement.
    pub fn read_network(r: &mut Reader<'_>) -> Result<Option<Self>> {
        match r.u8()? {
            0 => Ok(None),
            id => Self::read_payload(id, r, 0).map(Some),
        }
    }

    pub fn read_named(r: &mut Reader<'_>) -> Result<Self> {
        let id = r.u8()?;
        read_string(r)?;
        Self::read_payload(id, r, 0)
    }

    fn read_payload(id: u8, r: &mut Reader<'_>, depth: usize) -> Result<Self> {
        if depth > MAX_DEPTH {
            return Err(DecodeError::Invalid("NBT zu tief verschachtelt"));
        }
        // Jede Laenge wird vor dem Reservieren gegen die vorhandenen Daten geprueft.
        let checked = |r: &Reader<'_>, len: i32, size: usize| -> Result<usize> {
            let len = usize::try_from(len).map_err(|_| DecodeError::Invalid("NBT-Laenge"))?;
            if len.saturating_mul(size) > r.remaining() {
                return Err(DecodeError::Eof);
            }
            Ok(len)
        };
        Ok(match id {
            1 => Self::Byte(r.i8()?),
            2 => Self::Short(r.i16()?),
            3 => Self::Int(r.i32()?),
            4 => Self::Long(r.i64()?),
            5 => Self::Float(r.f32()?),
            6 => Self::Double(r.f64()?),
            7 => {
                let len = r.i32()?;
                let len = checked(r, len, 1)?;
                Self::ByteArray(r.take(len)?.to_vec())
            }
            8 => Self::String(read_string(r)?),
            9 => {
                let item = r.u8()?;
                let len = r.i32()?.max(0);
                if item == 0 {
                    if len > 0 {
                        return Err(DecodeError::Invalid("NBT-Liste ohne Typ"));
                    }
                    return Ok(Self::List(Vec::new()));
                }
                let len = checked(r, len, 1)?;
                let mut items = Vec::with_capacity(len.min(4096));
                for _ in 0..len {
                    items.push(unwrap_list_item(Self::read_payload(item, r, depth + 1)?));
                }
                Self::List(items)
            }
            10 => {
                let mut compound = Compound::new();
                loop {
                    let id = r.u8()?;
                    if id == 0 {
                        break;
                    }
                    let key = read_string(r)?;
                    compound.0.push((key, Self::read_payload(id, r, depth + 1)?));
                }
                Self::Compound(compound)
            }
            11 => {
                let len = r.i32()?;
                let len = checked(r, len, 4)?;
                Self::IntArray((0..len).map(|_| r.i32()).collect::<Result<_>>()?)
            }
            12 => {
                let len = r.i32()?;
                let len = checked(r, len, 8)?;
                Self::LongArray((0..len).map(|_| r.i64()).collect::<Result<_>>()?)
            }
            _ => return Err(DecodeError::Invalid("NBT-Typ")),
        })
    }
}

/// Gemischte Listen werden als Verbundliste geschrieben: jedes Element, das kein
/// Verbund ist, steckt dann in einem Verbund mit leerem Schluessel.
fn write_list(items: &[Nbt], out: &mut Vec<u8>) {
    let Some(first) = items.first() else {
        out.put_u8(0);
        out.put_i32(0);
        return;
    };
    let id = first.type_id();
    if items.iter().all(|i| i.type_id() == id) {
        out.put_u8(id);
        out.put_i32(items.len() as i32);
        items.iter().for_each(|i| i.write_payload(out));
        return;
    }
    out.put_u8(10);
    out.put_i32(items.len() as i32);
    for item in items {
        if let Nbt::Compound(_) = item {
            item.write_payload(out);
        } else {
            out.put_u8(item.type_id());
            write_string("", out);
            item.write_payload(out);
            out.put_u8(0);
        }
    }
}

fn unwrap_list_item(item: Nbt) -> Nbt {
    match item {
        Nbt::Compound(mut c) if c.0.len() == 1 && c.0[0].0.is_empty() => c.0.remove(0).1,
        other => other,
    }
}

/// Abgewandeltes UTF-8: NUL als zwei Bytes, Zeichen ausserhalb der
/// Grundebene als Ersatzpaar mit je drei Bytes.
fn write_string(text: &str, out: &mut Vec<u8>) {
    if text.bytes().all(|b| b != 0 && b < 0xF0) {
        let len = text.len().min(usize::from(u16::MAX));
        out.put_u16(len as u16);
        out.put_slice(&text.as_bytes()[..len]);
        return;
    }
    let start = out.len();
    out.put_u16(0);
    for unit in text.encode_utf16() {
        match unit {
            1..=0x7F => out.put_u8(unit as u8),
            0 | 0x80..=0x7FF => {
                out.put_u8(0xC0 | (unit >> 6) as u8);
                out.put_u8(0x80 | (unit & 0x3F) as u8);
            }
            _ => {
                out.put_u8(0xE0 | (unit >> 12) as u8);
                out.put_u8(0x80 | (unit >> 6 & 0x3F) as u8);
                out.put_u8(0x80 | (unit & 0x3F) as u8);
            }
        }
    }
    let len = (out.len() - start - 2).min(usize::from(u16::MAX));
    out.truncate(start + 2 + len);
    out[start..start + 2].copy_from_slice(&(len as u16).to_be_bytes());
}

fn read_string(r: &mut Reader<'_>) -> Result<String> {
    let len = usize::from(r.u16()?);
    let raw = r.take(len)?;
    if let Ok(text) = std::str::from_utf8(raw) {
        return Ok(text.to_owned());
    }
    let mut units = Vec::with_capacity(len);
    let mut i = 0;
    let cont = |i: usize| raw.get(i).map(|b| u16::from(b & 0x3F)).ok_or(DecodeError::InvalidUtf8);
    while i < raw.len() {
        let b = u16::from(raw[i]);
        if b < 0x80 {
            units.push(b);
            i += 1;
        } else if b >> 5 == 0b110 {
            units.push((b & 0x1F) << 6 | cont(i + 1)?);
            i += 2;
        } else if b >> 4 == 0b1110 {
            units.push((b & 0x0F) << 12 | cont(i + 1)? << 6 | cont(i + 2)?);
            i += 3;
        } else {
            return Err(DecodeError::InvalidUtf8);
        }
    }
    Ok(String::from_utf16_lossy(&units))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Nbt {
        Nbt::Compound(
            Compound::new()
                .with("byte", 1i8)
                .with("text", "Grüße 😀 \0 Ende")
                .with("longs", vec![1i64, -1, i64::MAX])
                .with("ints", vec![5i32, -6])
                .with("bytes", vec![1u8, 255])
                .with("list", vec![Nbt::Int(1), Nbt::Int(2)])
                .with("empty", Vec::<Nbt>::new())
                .with("nested", Compound::new().with("d", 1.5f64).with("f", 0.25f32)),
        )
    }

    #[test]
    fn network_and_named_roundtrip() {
        let value = sample();
        let mut out = Vec::new();
        value.write_network(&mut out);
        let mut r = Reader::new(&out);
        assert_eq!(Nbt::read_network(&mut r).unwrap(), Some(value.clone()));
        assert_eq!(r.remaining(), 0);

        out.clear();
        value.write_named("", &mut out);
        assert_eq!(Nbt::read_named(&mut Reader::new(&out)).unwrap(), value);
    }

    #[test]
    fn mixed_lists_are_wrapped_and_unwrapped() {
        let value = Nbt::List(vec![Nbt::Int(1), Nbt::from("zwei"), Compound::new().with("a", 1i8).into()]);
        let mut out = Vec::new();
        value.write_network(&mut out);
        assert_eq!(out[1], 10);
        assert_eq!(Nbt::read_network(&mut Reader::new(&out)).unwrap(), Some(value));
    }

    #[test]
    fn hostile_input_is_rejected_without_huge_allocations() {
        // Array behauptet zwei Milliarden Eintraege.
        let huge = [12u8, 0x7F, 0xFF, 0xFF, 0xFF];
        assert_eq!(Nbt::read_network(&mut Reader::new(&huge)), Err(DecodeError::Eof));
        // Tausendfach verschachtelte Listen.
        let mut deep = vec![9u8];
        for _ in 0..1000 {
            deep.extend_from_slice(&[9, 0, 0, 0, 1]);
        }
        assert!(Nbt::read_network(&mut Reader::new(&deep)).is_err());
        assert_eq!(Nbt::read_network(&mut Reader::new(&[0])).unwrap(), None);
    }
}
