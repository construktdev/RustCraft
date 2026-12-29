//! Packet framing: length prefix and optional zlib compression.

use std::cell::RefCell;
use std::fmt;

use bytes::{Buf, BufMut, BytesMut};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

use crate::buf::{Write, varint_len};

/// Largest permitted frame on the wire (three VarInt bytes).
pub const MAX_FRAME: usize = (1 << 21) - 1;
/// Upper limit for decompressed incoming packets. Protects against zip bombs.
pub const MAX_INBOUND_UNCOMPRESSED: usize = 2 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    BadLength,
    TooLarge(usize),
    /// Compressed below the threshold, or the stated size does not match.
    BadCompression,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadLength => f.write_str("invalid packet length"),
            Self::TooLarge(n) => write!(f, "Packet too large ({n} bytes)"),
            Self::BadCompression => f.write_str("invalid compression"),
        }
    }
}

impl std::error::Error for FrameError {}

/// State for compressing, about 300 KiB in size.
struct Packer {
    level: u32,
    compressor: Compress,
    scratch: Vec<u8>,
}

thread_local! {
    // Every packet is compressed on its own. The large zlib state therefore belongs to the thread
    // and not to the connection, which saves a lot of memory per player.
    static PACKER: RefCell<Option<Packer>> = const { RefCell::new(None) };
    static UNPACKER: RefCell<Option<Decompress>> = const { RefCell::new(None) };
}

/// Frees the compression memory of this thread until it is needed again.
pub fn rest() {
    PACKER.set(None);
    UNPACKER.set(None);
}

impl Packer {
    fn run(&mut self, payload: &[u8]) -> Result<(), FrameError> {
        self.scratch.clear();
        self.scratch.reserve(payload.len() + payload.len() / 1000 + 64);
        self.compressor.reset();
        loop {
            let read = self.compressor.total_in() as usize;
            match self.compressor.compress_vec(&payload[read..], &mut self.scratch, FlushCompress::Finish) {
                Ok(Status::StreamEnd) => return Ok(()),
                Ok(_) => {
                    let more = self.scratch.capacity().max(256);
                    self.scratch.reserve(more);
                }
                Err(_) => return Err(FrameError::BadCompression),
            }
        }
    }
}

/// Packs packets.
#[derive(Clone, Copy, Debug)]
pub struct FrameEncoder {
    threshold: Option<usize>,
    level: u32,
}

impl FrameEncoder {
    /// `threshold`: packets are compressed from this size on, `None` turns it off.
    pub fn new(threshold: Option<usize>, level: u32) -> Self {
        Self { threshold, level: level.min(9) }
    }

    pub fn threshold(&self) -> Option<usize> {
        self.threshold
    }

    pub fn set_threshold(&mut self, threshold: Option<usize>) {
        self.threshold = threshold;
    }

    /// Appends `payload` (packet ID and data) to `out` as a finished frame.
    pub fn encode(&self, payload: &[u8], out: &mut BytesMut) -> Result<(), FrameError> {
        let Some(threshold) = self.threshold else {
            if payload.len() > MAX_FRAME {
                return Err(FrameError::TooLarge(payload.len()));
            }
            out.reserve(payload.len() + 3);
            out.varint(payload.len() as i32);
            out.put_slice(payload);
            return Ok(());
        };

        if payload.len() < threshold {
            out.reserve(payload.len() + 4);
            out.varint(payload.len() as i32 + 1);
            out.put_u8(0);
            out.put_slice(payload);
            return Ok(());
        }

        PACKER.with_borrow_mut(|slot| {
            if slot.as_ref().is_none_or(|p| p.level != self.level) {
                let compressor = Compress::new(Compression::new(self.level), true);
                *slot = Some(Packer { level: self.level, compressor, scratch: Vec::new() });
            }
            let Some(packer) = slot else { return Err(FrameError::BadCompression) };
            packer.run(payload)?;
            let total = varint_len(payload.len() as i32) + packer.scratch.len();
            if total > MAX_FRAME {
                return Err(FrameError::TooLarge(total));
            }
            out.reserve(total + 3);
            out.varint(total as i32);
            out.varint(payload.len() as i32);
            out.put_slice(&packer.scratch);
            Ok(())
        })
    }
}

/// Unpacks the incoming data stream into individual packets.
pub struct FrameDecoder {
    threshold: Option<usize>,
    max_uncompressed: usize,
}

impl FrameDecoder {
    pub fn new(max_uncompressed: usize) -> Self {
        Self { threshold: None, max_uncompressed }
    }

    pub fn set_threshold(&mut self, threshold: Option<usize>) {
        self.threshold = threshold;
    }

    /// Writes the next complete packet to `out`. `Ok(false)` means that data is still missing.
    pub fn next(&mut self, input: &mut BytesMut, out: &mut Vec<u8>) -> Result<bool, FrameError> {
        let Some((len, header)) = peek_varint21(input)? else { return Ok(false) };
        if len == 0 {
            return Err(FrameError::BadLength);
        }
        if input.len() < header + len {
            input.reserve(header + len - input.len());
            return Ok(false);
        }
        input.advance(header);
        let frame = input.split_to(len);
        out.clear();

        let Some(threshold) = self.threshold else {
            out.extend_from_slice(&frame);
            return Ok(true);
        };

        let Some((size, header)) = peek_varint_any(&frame)? else { return Err(FrameError::BadLength) };
        let body = &frame[header..];
        if size == 0 {
            if body.is_empty() {
                return Err(FrameError::BadLength);
            }
            out.extend_from_slice(body);
            return Ok(true);
        }
        if size < threshold {
            return Err(FrameError::BadCompression);
        }
        if size > self.max_uncompressed {
            return Err(FrameError::TooLarge(size));
        }

        UNPACKER.with_borrow_mut(|slot| {
            let unpacker = slot.get_or_insert_with(|| Decompress::new(true));
            unpacker.reset(true);
            unpack(unpacker, body, size, out)
        })?;
        Ok(true)
    }
}

/// Decompresses exactly `size` bytes, anything else is an error.
fn unpack(unpacker: &mut Decompress, body: &[u8], size: usize, out: &mut Vec<u8>) -> Result<(), FrameError> {
    // One spare byte: if the stream yields more than announced, it is noticed.
    out.resize(size + 1, 0);
    loop {
        let (read, written) = (unpacker.total_in(), unpacker.total_out());
        let status = unpacker
            .decompress(&body[read as usize..], &mut out[written as usize..], FlushDecompress::Finish)
            .map_err(|_| FrameError::BadCompression)?;
        if status == Status::StreamEnd {
            break;
        }
        let progress = unpacker.total_in() > read || unpacker.total_out() > written;
        if !progress || unpacker.total_out() > size as u64 {
            return Err(FrameError::BadCompression);
        }
    }
    if unpacker.total_out() != size as u64 {
        return Err(FrameError::BadCompression);
    }
    out.truncate(size);
    Ok(())
}

/// Frame length: at most three bytes. Returns the value and the number of bytes read.
fn peek_varint21(buf: &[u8]) -> Result<Option<(usize, usize)>, FrameError> {
    peek(buf, 3)
}

fn peek_varint_any(buf: &[u8]) -> Result<Option<(usize, usize)>, FrameError> {
    peek(buf, 4)
}

fn peek(buf: &[u8], max: usize) -> Result<Option<(usize, usize)>, FrameError> {
    let mut value = 0usize;
    for i in 0..max {
        let Some(byte) = buf.get(i) else { return Ok(None) };
        value |= usize::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok(Some((value, i + 1)));
        }
    }
    Err(FrameError::BadLength)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(threshold: Option<usize>, payloads: &[Vec<u8>]) {
        let encoder = FrameEncoder::new(threshold, 6);
        let mut decoder = FrameDecoder::new(MAX_INBOUND_UNCOMPRESSED);
        decoder.set_threshold(threshold);
        let mut wire = BytesMut::new();
        for p in payloads {
            encoder.encode(p, &mut wire).unwrap();
        }
        // Deliver byte by byte: the decoder has to cope with arbitrary fragments.
        let mut input = BytesMut::new();
        let mut out = Vec::new();
        let mut got = Vec::new();
        for byte in wire {
            input.put_u8(byte);
            while decoder.next(&mut input, &mut out).unwrap() {
                got.push(out.clone());
            }
        }
        assert_eq!(got, payloads);
        assert!(input.is_empty());
    }

    #[test]
    fn frames_survive_with_and_without_compression() {
        let noisy: Vec<u8> = (0..5000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let payloads = [vec![1], vec![7; 255], vec![9; 256], vec![3; 100_000], noisy];
        roundtrip(None, &payloads);
        roundtrip(Some(256), &payloads);
        roundtrip(Some(0), &payloads);
    }

    #[test]
    fn rejects_zip_bomb_and_bad_sizes() {
        let encoder = FrameEncoder::new(Some(64), 9);
        let mut wire = BytesMut::new();
        encoder.encode(&vec![0; 4 << 20], &mut wire).unwrap();
        let mut decoder = FrameDecoder::new(MAX_INBOUND_UNCOMPRESSED);
        decoder.set_threshold(Some(64));
        assert_eq!(decoder.next(&mut wire, &mut Vec::new()), Err(FrameError::TooLarge(4 << 20)));

        // Claimed size smaller than the actual content.
        let mut lie = BytesMut::new();
        let mut packed = Vec::new();
        let mut c = Compress::new(Compression::fast(), true);
        packed.reserve(1000);
        c.compress_vec(&[5; 500], &mut packed, FlushCompress::Finish).unwrap();
        lie.varint((packed.len() + 1) as i32);
        lie.varint(100);
        lie.put_slice(&packed);
        assert_eq!(decoder.next(&mut lie, &mut Vec::new()), Err(FrameError::BadCompression));

        let mut zero = BytesMut::from(&[0u8][..]);
        assert_eq!(decoder.next(&mut zero, &mut Vec::new()), Err(FrameError::BadLength));
        let mut long = BytesMut::from(&[0xFFu8, 0xFF, 0xFF, 0x01][..]);
        assert_eq!(decoder.next(&mut long, &mut Vec::new()), Err(FrameError::BadLength));
    }
}
