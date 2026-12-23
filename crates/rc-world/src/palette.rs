//! Gepackte Speicherung von Blockzustaenden und Biomen einer Sektion.
//!
//! Das Speicherformat entspricht dem Netzwerkformat. Das Senden eines Chunks ist
//! dadurch fast nur noch Kopieren, und eintoenige Sektionen kosten wenige Bytes.

use bytes::BufMut;
use rc_protocol::Write;

pub const VOLUME: usize = 4096;
const MIN_BITS: u8 = 4;
const MAX_BITS: u8 = 8;
/// Breite, mit der Zustaende ohne Palette im Speicher liegen.
const DIRECT_BITS: u8 = 16;

#[derive(Clone, Debug)]
pub enum BlockStorage {
    /// Alle 4096 Felder gleich
    Single(u16),
    Paletted {
        bits: u8,
        palette: Vec<u16>,
        data: Box<[u64]>,
    },
    Direct(Box<[u64]>),
}

/// Ruft `$body` mit der Bitbreite als Konstante auf. So werden Division und Modulo
/// zu Multiplikationen, was in heissen Schleifen deutlich zaehlt.
macro_rules! with_bits {
    ($bits:expr, $b:ident => $body:expr) => {
        match $bits {
            4 => {
                const $b: usize = 4;
                $body
            }
            5 => {
                const $b: usize = 5;
                $body
            }
            6 => {
                const $b: usize = 6;
                $body
            }
            7 => {
                const $b: usize = 7;
                $body
            }
            _ => {
                const $b: usize = 8;
                $body
            }
        }
    };
}

const fn words(bits: usize) -> usize {
    VOLUME.div_ceil(64 / bits)
}

#[inline]
fn read<const B: usize>(data: &[u64], index: usize) -> usize {
    let per = 64 / B;
    (data[index / per] >> (index % per * B)) as usize & ((1 << B) - 1)
}

#[inline]
fn write<const B: usize>(data: &mut [u64], index: usize, value: usize) {
    let per = 64 / B;
    let shift = index % per * B;
    let word = &mut data[index / per];
    *word = *word & !(((1u64 << B) - 1) << shift) | (value as u64) << shift;
}

impl BlockStorage {
    /// Baut die kleinste passende Darstellung.
    pub fn from_states(states: &[u16; VOLUME]) -> Self {
        let first = states[0];
        if states.iter().all(|s| *s == first) {
            return Self::Single(first);
        }
        let mut palette: Vec<u16> = Vec::with_capacity(16);
        let mut indices = [0u8; VOLUME];
        let (mut last, mut last_index) = (first, 0u8);
        palette.push(first);
        for (state, slot) in states.iter().zip(&mut indices) {
            // Nachbarfelder sind meist gleich, das erspart die Suche.
            if *state != last {
                last = *state;
                last_index = match palette.iter().position(|p| *p == last) {
                    Some(i) => i as u8,
                    None if palette.len() == 256 => return Self::direct(states),
                    None => {
                        palette.push(last);
                        (palette.len() - 1) as u8
                    }
                };
            }
            *slot = last_index;
        }
        let bits = bits_for(palette.len());
        let data = with_bits!(bits, B => pack::<B>(&indices));
        Self::Paletted { bits, palette, data }
    }

    fn direct(states: &[u16; VOLUME]) -> Self {
        let mut data = vec![0u64; words(16)].into_boxed_slice();
        for (word, chunk) in data.iter_mut().zip(states.as_chunks::<4>().0) {
            *word =
                u64::from(chunk[0]) | u64::from(chunk[1]) << 16 | u64::from(chunk[2]) << 32 | u64::from(chunk[3]) << 48;
        }
        Self::Direct(data)
    }

    #[inline]
    pub fn get(&self, index: usize) -> u16 {
        match self {
            Self::Single(state) => *state,
            Self::Paletted { bits, palette, data } => with_bits!(*bits, B => palette[read::<B>(data, index)]),
            Self::Direct(data) => read::<16>(data, index) as u16,
        }
    }

    /// Setzt ein Feld und liefert den vorherigen Zustand.
    pub fn set(&mut self, index: usize, state: u16) -> u16 {
        let old = self.get(index);
        if old == state {
            return old;
        }
        match self {
            Self::Single(single) => {
                let mut data = vec![0u64; words(4)].into_boxed_slice();
                write::<4>(&mut data, index, 1);
                *self = Self::Paletted { bits: 4, palette: vec![*single, state], data };
            }
            Self::Direct(data) => write::<16>(data, index, usize::from(state)),
            Self::Paletted { bits, palette, data } => {
                let slot = match palette.iter().position(|p| *p == state) {
                    Some(slot) => slot,
                    None if palette.len() < 1 << *bits => {
                        palette.push(state);
                        palette.len() - 1
                    }
                    None => {
                        // Palette voll: neu aufbauen, dabei fallen verwaiste Eintraege weg.
                        let mut states = [0u16; VOLUME];
                        self.unpack(&mut states);
                        states[index] = state;
                        *self = Self::from_states(&states);
                        return old;
                    }
                };
                with_bits!(*bits, B => write::<B>(data, index, slot));
            }
        }
        old
    }

    pub fn unpack(&self, out: &mut [u16; VOLUME]) {
        match self {
            Self::Single(state) => out.fill(*state),
            Self::Paletted { bits, palette, data } => with_bits!(*bits, B => {
                for (word, chunk) in data.iter().zip(out.chunks_mut(64 / B)) {
                    let mut word = *word;
                    for slot in chunk {
                        *slot = palette[word as usize & ((1 << B) - 1)];
                        word >>= B;
                    }
                }
            }),
            Self::Direct(data) => {
                for (word, chunk) in data.iter().zip(out.as_chunks_mut::<4>().0) {
                    for (i, slot) in chunk.iter_mut().enumerate() {
                        *slot = (word >> (16 * i)) as u16;
                    }
                }
            }
        }
    }

    /// Kommt einer der Zustaende vor? Prueft nur die Palette, kann also bei
    /// verwaisten Eintraegen auch dann `true` liefern, wenn keiner mehr vorkommt.
    pub fn may_contain(&self, mut test: impl FnMut(u16) -> bool) -> bool {
        match self {
            Self::Single(state) => test(*state),
            Self::Paletted { palette, .. } => palette.iter().any(|s| test(*s)),
            Self::Direct(_) => true,
        }
    }

    /// Belegter Heap-Speicher in Bytes.
    pub fn heap_size(&self) -> usize {
        match self {
            Self::Single(_) => 0,
            Self::Paletted { palette, data, .. } => palette.capacity() * 2 + data.len() * 8,
            Self::Direct(data) => data.len() * 8,
        }
    }

    /// Netzwerkform. `direct_bits` muss der Breite entsprechen, die der Client aus
    /// der Anzahl aller Zustaende berechnet.
    pub fn encode(&self, direct_bits: u8, out: &mut Vec<u8>) {
        match self {
            Self::Single(state) => {
                out.put_u8(0);
                out.varint(i32::from(*state));
            }
            Self::Paletted { bits, palette, data } => {
                out.put_u8(*bits);
                out.varint(palette.len() as i32);
                palette.iter().for_each(|s| out.varint(i32::from(*s)));
                put_longs(data, out);
            }
            Self::Direct(data) => {
                out.put_u8(direct_bits);
                if direct_bits == DIRECT_BITS {
                    put_longs(data, out);
                } else {
                    let mut states = [0u16; VOLUME];
                    self.unpack(&mut states);
                    let values = states.map(u64::from);
                    put_longs(&pack_values(&values, usize::from(direct_bits)), out);
                }
            }
        }
    }
}

fn bits_for(entries: usize) -> u8 {
    ((usize::BITS - (entries - 1).leading_zeros()) as u8).clamp(MIN_BITS, MAX_BITS)
}

fn pack<const B: usize>(indices: &[u8; VOLUME]) -> Box<[u64]> {
    indices.chunks(64 / B).map(|chunk| chunk.iter().rev().fold(0u64, |word, i| word << B | u64::from(*i))).collect()
}

fn put_longs(data: &[u64], out: &mut Vec<u8>) {
    out.reserve(data.len() * 8);
    data.iter().for_each(|word| out.extend_from_slice(&word.to_be_bytes()));
}

/// Packt beliebige Werte ohne Eintraege ueber Wortgrenzen hinweg.
pub fn pack_values(values: &[u64], bits: usize) -> Vec<u64> {
    let mask = (1u64 << bits) - 1;
    values.chunks(64 / bits).map(|chunk| chunk.iter().rev().fold(0u64, |word, v| word << bits | v & mask)).collect()
}

/// Gegenstueck zu [`pack_values`]. Liefert `None`, wenn zu wenige Daten vorliegen.
pub fn unpack_values(data: &[i64], bits: usize, count: usize) -> Option<Vec<u64>> {
    if bits == 0 || bits > 32 || data.len() < count.div_ceil(64 / bits) {
        return None;
    }
    let mask = (1u64 << bits) - 1;
    let per = 64 / bits;
    Some((0..count).map(|i| data[i / per] as u64 >> (i % per * bits) & mask).collect())
}

/// Biome einer Sektion im Raster 4x4x4.
#[derive(Clone, Debug, PartialEq)]
pub enum BiomeStorage {
    Single(u8),
    Mixed(Box<[u8; 64]>),
}

impl BiomeStorage {
    pub fn from_array(biomes: [u8; 64]) -> Self {
        if biomes.iter().all(|b| *b == biomes[0]) { Self::Single(biomes[0]) } else { Self::Mixed(Box::new(biomes)) }
    }

    #[inline]
    pub fn get(&self, index: usize) -> u8 {
        match self {
            Self::Single(biome) => *biome,
            Self::Mixed(biomes) => biomes[index],
        }
    }

    pub fn encode(&self, biome_count: usize, out: &mut Vec<u8>) {
        match self {
            Self::Single(biome) => {
                out.put_u8(0);
                out.varint(i32::from(*biome));
            }
            Self::Mixed(biomes) => {
                let mut palette: Vec<u8> = Vec::with_capacity(8);
                for biome in biomes.iter() {
                    if !palette.contains(biome) {
                        palette.push(*biome);
                    }
                }
                if palette.len() <= 8 {
                    let bits = (usize::BITS - (palette.len() - 1).leading_zeros()).max(1) as usize;
                    out.put_u8(bits as u8);
                    out.varint(palette.len() as i32);
                    palette.iter().for_each(|b| out.varint(i32::from(*b)));
                    let indices = biomes.map(|b| palette.iter().position(|p| *p == b).unwrap_or(0) as u64);
                    put_longs(&pack_values(&indices, bits), out);
                } else {
                    let bits = (usize::BITS - (biome_count.max(2) - 1).leading_zeros()) as usize;
                    out.put_u8(bits as u8);
                    put_longs(&pack_values(&biomes.map(u64::from), bits), out);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_data::Rng;

    /// Vergleicht gegen ein einfaches Feld als Referenz.
    #[test]
    fn storage_matches_reference_under_random_edits() {
        for variety in [2u32, 15, 16, 40, 200, 255, 256, 300, 4000] {
            let mut rng = Rng::new(u64::from(variety));
            let mut reference = [5u16; VOLUME];
            let mut storage = BlockStorage::from_states(&reference);
            for step in 0..20_000 {
                let index = rng.below(VOLUME as u32) as usize;
                let state = rng.below(variety) as u16 * 7;
                assert_eq!(storage.set(index, state), std::mem::replace(&mut reference[index], state));
                if step % 5000 == 0 {
                    let mut all = [0; VOLUME];
                    storage.unpack(&mut all);
                    assert!(all == reference);
                }
            }
            assert!((0..VOLUME).all(|i| storage.get(i) == reference[i]));
            let rebuilt = BlockStorage::from_states(&reference);
            assert!((0..VOLUME).all(|i| rebuilt.get(i) == reference[i]));
            // Die Startfuellung (5) kommt als weiterer Wert hinzu.
            assert_eq!(matches!(rebuilt, BlockStorage::Direct(_)), variety + 1 > 256, "Vielfalt {variety}");
        }
    }

    #[test]
    fn uniform_sections_stay_tiny() {
        let storage = BlockStorage::from_states(&[42; VOLUME]);
        assert!(matches!(storage, BlockStorage::Single(42)));
        assert_eq!(storage.heap_size(), 0);
        let mut out = Vec::new();
        storage.encode(16, &mut out);
        assert_eq!(out, [0, 42]);
    }

    #[test]
    fn wire_layout_has_first_entry_in_low_bits() {
        let mut states = [0u16; VOLUME];
        states[0] = 9;
        states[17] = 9;
        let storage = BlockStorage::from_states(&states);
        let mut out = Vec::new();
        storage.encode(16, &mut out);
        // 4 Bit, zwei Paletteneintraege (9, 0), dann 256 Worte zu je 16 Feldern
        assert_eq!(out[..4], [4, 2, 9, 0]);
        assert_eq!(out.len(), 4 + 256 * 8);
        assert_eq!(out[4..12], 0x1111_1111_1111_1110u64.to_be_bytes());
        assert_eq!(out[12..20], 0x1111_1111_1111_1101u64.to_be_bytes());
    }

    #[test]
    fn pack_and_unpack_agree_for_all_widths() {
        for bits in 1..=16 {
            let values: Vec<u64> = (0..300).map(|i| i * 2_654_435 % (1 << bits)).collect();
            let packed: Vec<i64> = pack_values(&values, bits).into_iter().map(|w| w as i64).collect();
            assert_eq!(unpack_values(&packed, bits, 300).unwrap(), values);
            assert_eq!(unpack_values(&packed[1..], bits, 300), None);
        }
    }

    #[test]
    fn biomes_choose_smallest_format() {
        let mut out = Vec::new();
        BiomeStorage::from_array([3; 64]).encode(67, &mut out);
        assert_eq!(out, [0, 3]);
        out.clear();
        BiomeStorage::from_array(std::array::from_fn(|i| (i % 2) as u8)).encode(67, &mut out);
        assert_eq!((out[0], out.len()), (1, 1 + 3 + 8));
        out.clear();
        BiomeStorage::from_array(std::array::from_fn(|i| i as u8)).encode(67, &mut out);
        assert_eq!((out[0], out.len()), (7, 1 + 8 * 8));
    }
}
