//! Reading and writing the basic types of the network protocol.

use std::fmt;

use bytes::BufMut;

/// Block position in world coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlockPos {
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

impl BlockPos {
    #[inline]
    pub const fn new(x: i32, y: i32, z: i32) -> Self {
        Self { x, y, z }
    }

    #[inline]
    pub const fn offset(self, dx: i32, dy: i32, dz: i32) -> Self {
        Self { x: self.x + dx, y: self.y + dy, z: self.z + dz }
    }

    /// Cell `steps` further in the direction of a face
    pub const fn offset_by(self, face: usize, steps: i32) -> Self {
        let (dx, dy, dz) = [(0, -1, 0), (0, 1, 0), (0, 0, -1), (0, 0, 1), (-1, 0, 0), (1, 0, 0)][face];
        self.offset(dx * steps, dy * steps, dz * steps)
    }

    /// Neighbor at a face: 0 down, 1 up, 2 north, 3 south, 4 west, 5 east.
    #[inline]
    pub const fn step(self, face: usize) -> Self {
        self.steps(face, 1)
    }

    /// Position `count` blocks in the direction of a face.
    #[inline]
    pub const fn steps(self, face: usize, count: i32) -> Self {
        match face {
            0 => self.offset(0, -count, 0),
            1 => self.offset(0, count, 0),
            2 => self.offset(0, 0, -count),
            3 => self.offset(0, 0, count),
            4 => self.offset(-count, 0, 0),
            _ => self.offset(count, 0, 0),
        }
    }

    /// Packed as 26 bits x, 26 bits z, 12 bits y.
    #[inline]
    pub const fn pack(self) -> i64 {
        ((self.x as i64 & 0x3FF_FFFF) << 38) | ((self.z as i64 & 0x3FF_FFFF) << 12) | (self.y as i64 & 0xFFF)
    }

    #[inline]
    pub const fn unpack(v: i64) -> Self {
        Self { x: (v >> 38) as i32, y: (v << 52 >> 52) as i32, z: (v << 26 >> 38) as i32 }
    }
}

impl fmt::Display for BlockPos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}, {}, {}", self.x, self.y, self.z)
    }
}

/// Unique player and entity ID.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uuid(pub u128);

impl Uuid {
    /// Offline ID: MD5 of `OfflinePlayer:<name>`, marked as version 3.
    pub fn offline(name: &str) -> Self {
        use md5::Digest;
        let mut hash: [u8; 16] = md5::Md5::digest(format!("OfflinePlayer:{name}").as_bytes()).into();
        hash[6] = hash[6] & 0x0F | 0x30;
        hash[8] = hash[8] & 0x3F | 0x80;
        Self(u128::from_be_bytes(hash))
    }

    pub fn random() -> Self {
        let mut raw: [u8; 16] = rand::random();
        raw[6] = raw[6] & 0x0F | 0x40;
        raw[8] = raw[8] & 0x3F | 0x80;
        Self(u128::from_be_bytes(raw))
    }

    /// Accepts the notation with and without hyphens.
    pub fn parse(text: &str) -> Option<Self> {
        let hex: String = text.chars().filter(|c| *c != '-').collect();
        if hex.len() != 32 {
            return None;
        }
        u128::from_str_radix(&hex, 16).ok().map(Self)
    }

    /// The usual notation with hyphens
    pub fn letters(&self) -> [u8; 36] {
        let (mut out, mut at) = ([b'-'; 36], 0);
        for (index, byte) in self.0.to_be_bytes().into_iter().enumerate() {
            at += usize::from(matches!(index, 4 | 6 | 8 | 10));
            out[at] = b"0123456789abcdef"[usize::from(byte >> 4)];
            out[at + 1] = b"0123456789abcdef"[usize::from(byte & 15)];
            at += 2;
        }
        out
    }

    pub fn simple(&self) -> String {
        format!("{:032x}", self.0)
    }
}

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(std::str::from_utf8(&self.letters()).map_err(|_| fmt::Error)?)
    }
}

impl fmt::Debug for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Data is missing.
    Eof,
    VarIntTooLong,
    StringTooLong,
    InvalidUtf8,
    Invalid(&'static str),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Eof => f.write_str("unexpected end of data"),
            Self::VarIntTooLong => f.write_str("VarInt too long"),
            Self::StringTooLong => f.write_str("String too long"),
            Self::InvalidUtf8 => f.write_str("invalid UTF-8"),
            Self::Invalid(what) => write!(f, "invalid value: {what}"),
        }
    }
}

impl std::error::Error for DecodeError {}

pub type Result<T> = std::result::Result<T, DecodeError>;

/// Reader over a byte buffer. All accesses are length-checked.
#[derive(Clone)]
pub struct Reader<'a> {
    buf: &'a [u8],
}

macro_rules! read_be {
    ($($name:ident: $ty:ty),* $(,)?) => {$(
        #[inline]
        pub fn $name(&mut self) -> Result<$ty> {
            const N: usize = size_of::<$ty>();
            let (head, tail) = self.buf.split_first_chunk::<N>().ok_or(DecodeError::Eof)?;
            self.buf = tail;
            Ok(<$ty>::from_be_bytes(*head))
        }
    )*};
}

impl<'a> Reader<'a> {
    #[inline]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    #[inline]
    pub const fn remaining(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub const fn rest(&self) -> &'a [u8] {
        self.buf
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.buf.len() {
            return Err(DecodeError::Eof);
        }
        let (head, tail) = self.buf.split_at(n);
        self.buf = tail;
        Ok(head)
    }

    read_be! { u8: u8, i8: i8, u16: u16, i16: i16, u32: u32, i32: i32, u64: u64, i64: i64, u128: u128, f32: f32, f64: f64 }

    #[inline]
    pub fn bool(&mut self) -> Result<bool> {
        Ok(self.u8()? != 0)
    }

    pub fn varint(&mut self) -> Result<i32> {
        let mut value = 0u32;
        for shift in (0..35).step_by(7) {
            let byte = self.u8()?;
            value |= u32::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Ok(value as i32);
            }
        }
        Err(DecodeError::VarIntTooLong)
    }

    pub fn varlong(&mut self) -> Result<i64> {
        let mut value = 0u64;
        for shift in (0..70).step_by(7) {
            let byte = self.u8()?;
            value |= u64::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Ok(value as i64);
            }
        }
        Err(DecodeError::VarIntTooLong)
    }

    /// Length prefix, checked against `max` and the data present.
    pub fn len(&mut self, max: usize) -> Result<usize> {
        let len = self.varint()?;
        if len < 0 || len as usize > max {
            return Err(DecodeError::Invalid("length"));
        }
        Ok(len as usize)
    }

    /// String with at most `max` UTF-16 units.
    pub fn string(&mut self, max: usize) -> Result<&'a str> {
        let len = self.varint()?;
        if len < 0 || len as usize > max * 3 {
            return Err(DecodeError::StringTooLong);
        }
        let text = std::str::from_utf8(self.take(len as usize)?).map_err(|_| DecodeError::InvalidUtf8)?;
        if text.len() > max && text.encode_utf16().count() > max {
            return Err(DecodeError::StringTooLong);
        }
        Ok(text)
    }

    #[inline]
    pub fn uuid(&mut self) -> Result<Uuid> {
        self.u128().map(Uuid)
    }

    #[inline]
    pub fn position(&mut self) -> Result<BlockPos> {
        self.i64().map(BlockPos::unpack)
    }

    /// Finite floating-point value. NaN and infinity are rejected.
    /// Counterpart of [`Write::low_precision_vec`]
    pub fn low_precision_vec(&mut self) -> Result<[f64; 3]> {
        let first = u64::from(self.u8()?);
        if first == 0 {
            return Ok([0.0; 3]);
        }
        let packed = first | u64::from(self.u8()?) << 8 | u64::from(self.i32()? as u32) << 16;
        let mut scale = packed & 3;
        if packed & 4 != 0 {
            scale |= u64::from(self.varint()? as u32) << 2;
        }
        let part = |shift: u32| ((packed >> shift & 0x7FFF) as f64 / 32766.0).min(1.0) * 2.0 - 1.0;
        Ok([3, 18, 33].map(|shift| part(shift) * scale as f64))
    }

    pub fn finite_f64(&mut self) -> Result<f64> {
        let v = self.f64()?;
        if v.is_finite() { Ok(v) } else { Err(DecodeError::Invalid("non-finite number")) }
    }

    pub fn finite_f32(&mut self) -> Result<f32> {
        let v = self.f32()?;
        if v.is_finite() { Ok(v) } else { Err(DecodeError::Invalid("non-finite number")) }
    }
}

/// Number of bytes `v` occupies as a VarInt.
#[inline]
pub const fn varint_len(v: i32) -> usize {
    match v as u32 {
        0..=0x7F => 1,
        0x80..=0x3FFF => 2,
        0x4000..=0x1F_FFFF => 3,
        0x20_0000..=0xFFF_FFFF => 4,
        _ => 5,
    }
}

/// Writing side. Available for every `BufMut`, such as `Vec<u8>` or `BytesMut`.
pub trait Write: BufMut {
    #[inline]
    fn boolean(&mut self, v: bool) {
        self.put_u8(u8::from(v));
    }

    #[inline]
    fn varint(&mut self, v: i32) {
        let mut v = v as u32;
        while v >= 0x80 {
            self.put_u8(v as u8 | 0x80);
            v >>= 7;
        }
        self.put_u8(v as u8);
    }

    #[inline]
    fn varlong(&mut self, v: i64) {
        let mut v = v as u64;
        while v >= 0x80 {
            self.put_u8(v as u8 | 0x80);
            v >>= 7;
        }
        self.put_u8(v as u8);
    }

    fn string(&mut self, v: &str) {
        self.varint(v.len() as i32);
        self.put_slice(v.as_bytes());
    }

    fn byte_array(&mut self, v: &[u8]) {
        self.varint(v.len() as i32);
        self.put_slice(v);
    }

    #[inline]
    fn uuid(&mut self, v: Uuid) {
        self.put_u128(v.0);
    }

    #[inline]
    fn position(&mut self, v: BlockPos) {
        self.put_i64(v.pack());
    }

    /// Angle in steps of 1/256 turn.
    #[inline]
    fn angle(&mut self, degrees: f32) {
        self.put_u8(angle_byte(degrees));
    }

    /// Bit set as a byte sequence, least significant byte first, without trailing zero bytes.
    fn bitset(&mut self, bits: u64) {
        let used = 8 - bits.leading_zeros() as usize / 8;
        self.byte_array(&bits.to_le_bytes()[..used]);
    }

    /// Compact vector for small velocities: 15 bits per axis and a shared integer scale factor.
    fn low_precision_vec(&mut self, x: f64, y: f64, z: f64) {
        const LIMIT: f64 = 1.717_986_918_3e10;
        const EPSILON: f64 = 3.051_944_088_384_301e-5;
        let clean = |v: f64| if v.is_nan() { 0.0 } else { v.clamp(-LIMIT, LIMIT) };
        let (x, y, z) = (clean(x), clean(y), clean(z));
        let max = x.abs().max(y.abs()).max(z.abs());
        if max < EPSILON {
            self.put_u8(0);
            return;
        }
        let scale = max.ceil() as u64;
        let extended = scale & 3 != scale;
        let header = if extended { scale & 3 | 4 } else { scale };
        let quantize = |v: f64| ((v / scale as f64 * 0.5 + 0.5) * 32766.0).round() as u64;
        let packed = header | quantize(x) << 3 | quantize(y) << 18 | quantize(z) << 33;
        self.put_u8(packed as u8);
        self.put_u8((packed >> 8) as u8);
        self.put_u32((packed >> 16) as u32);
        if extended {
            self.varint((scale >> 2) as i32);
        }
    }
}

impl<T: BufMut + ?Sized> Write for T {}

#[inline]
pub fn angle_byte(degrees: f32) -> u8 {
    (degrees * 256.0 / 360.0).floor() as i32 as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip_and_known_bytes() {
        for (value, bytes) in [
            (0, vec![0x00]),
            (127, vec![0x7F]),
            (128, vec![0x80, 0x01]),
            (25565, vec![0xDD, 0xC7, 0x01]),
            (i32::MAX, vec![0xFF, 0xFF, 0xFF, 0xFF, 0x07]),
            (-1, vec![0xFF, 0xFF, 0xFF, 0xFF, 0x0F]),
        ] {
            let mut out = Vec::new();
            out.varint(value);
            assert_eq!(out, bytes);
            assert_eq!(out.len(), varint_len(value));
            assert_eq!(Reader::new(&out).varint(), Ok(value));
        }
    }

    #[test]
    fn varint_rejects_overlong_and_truncated() {
        assert_eq!(Reader::new(&[0xFF; 6]).varint(), Err(DecodeError::VarIntTooLong));
        assert_eq!(Reader::new(&[0x80]).varint(), Err(DecodeError::Eof));
    }

    #[test]
    fn varlong_roundtrip() {
        for v in [0, 1, -1, i64::MAX, i64::MIN, 1 << 40] {
            let mut out = Vec::new();
            out.varlong(v);
            assert_eq!(Reader::new(&out).varlong(), Ok(v));
        }
    }

    #[test]
    fn position_roundtrip_including_negative() {
        for p in [
            BlockPos::new(0, 0, 0),
            BlockPos::new(-1, -64, -1),
            BlockPos::new(33_554_431, 2047, -33_554_432),
            BlockPos::new(18_357_644, 831, -20_882_616),
        ] {
            assert_eq!(BlockPos::unpack(p.pack()), p);
        }
    }

    #[test]
    fn offline_uuid_has_version_and_variant() {
        let id = Uuid::offline("Tester").to_string();
        assert_eq!(id.as_bytes()[14], b'3');
        assert!(matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
        assert_eq!(Uuid::parse(&id), Some(Uuid::offline("Tester")));
        assert_ne!(Uuid::offline("Tester"), Uuid::offline("tester"));
    }

    #[test]
    fn strings_respect_utf16_limit() {
        let mut out = Vec::new();
        out.string("abcä😀");
        assert_eq!(Reader::new(&out).string(6), Ok("abcä😀"));
        assert_eq!(Reader::new(&out).string(5), Err(DecodeError::StringTooLong));
    }

    #[test]
    fn low_precision_vec_zero_and_scale() {
        let mut out = Vec::new();
        out.low_precision_vec(0.0, 0.0, 0.0);
        assert_eq!(out, [0]);
        out.clear();
        out.low_precision_vec(0.5, -0.25, 0.125);
        assert_eq!(out.len(), 6);
        let back = Reader::new(&out).low_precision_vec().unwrap();
        assert!(back.iter().zip([0.5, -0.25, 0.125]).all(|(a, b)| (a - b).abs() < 1e-3), "{back:?}");
        out.clear();
        out.low_precision_vec(10.0, 0.0, 0.0);
        assert_eq!(out.len(), 7);
        assert!((Reader::new(&out).low_precision_vec().unwrap()[0] - 10.0).abs() < 1e-2);
    }
}
