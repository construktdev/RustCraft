//! Connection encryption, login keys and signatures.
//!
//! AES-128-CFB8 for the data stream is dictated by the client and cannot be chosen. The size of the
//! login key, on the other hand, is determined by the server.

use aes::Aes128Enc;
use aes::cipher::{Block, BlockCipherEncrypt, KeyInit};
use hmac::Mac;
use rsa::pkcs8::EncodePublicKey;
use rsa::{Pkcs1v15Encrypt, PrivateKey};
use sha1::Digest;

/// Blocks that pass through the AES unit simultaneously when decrypting.
const LANES: usize = 16;

/// Encrypts the outgoing data stream. CFB8 makes every byte depend on the previous ciphertext and
/// therefore cannot be parallelized in this direction.
pub struct Encryptor {
    cipher: Aes128Enc,
    iv: [u8; 16],
}

impl Encryptor {
    pub fn new(secret: &[u8; 16]) -> Self {
        Self { cipher: Aes128Enc::new(&(*secret).into()), iv: *secret }
    }

    pub fn apply(&mut self, data: &mut [u8]) {
        const STEP: usize = 128;
        // Sliding window instead of a 16-byte shift per data byte.
        let mut window = [0u8; 16 + STEP];
        for chunk in data.chunks_mut(STEP) {
            window[..16].copy_from_slice(&self.iv);
            for (i, byte) in chunk.iter_mut().enumerate() {
                let mut block = Block::<Aes128Enc>::default();
                block.copy_from_slice(&window[i..i + 16]);
                self.cipher.encrypt_block(&mut block);
                *byte ^= block[0];
                window[i + 16] = *byte;
            }
            self.iv.copy_from_slice(&window[chunk.len()..chunk.len() + 16]);
        }
    }
}

/// Decrypts the incoming data stream. Here all input blocks are known in advance, so several are
/// computed at once.
pub struct Decryptor {
    cipher: Aes128Enc,
    iv: [u8; 16],
}

impl Decryptor {
    pub fn new(secret: &[u8; 16]) -> Self {
        Self { cipher: Aes128Enc::new(&(*secret).into()), iv: *secret }
    }

    pub fn apply(&mut self, data: &mut [u8]) {
        let mut window = [0u8; 16 + LANES];
        let mut blocks = [Block::<Aes128Enc>::default(); LANES];
        for chunk in data.chunks_mut(LANES) {
            let n = chunk.len();
            window[..16].copy_from_slice(&self.iv);
            window[16..16 + n].copy_from_slice(chunk);
            for (i, block) in blocks[..n].iter_mut().enumerate() {
                block.copy_from_slice(&window[i..i + 16]);
            }
            self.cipher.encrypt_blocks(&mut blocks[..n]);
            for (byte, block) in chunk.iter_mut().zip(&blocks) {
                *byte ^= block[0];
            }
            self.iv.copy_from_slice(&window[n..n + 16]);
        }
    }
}

/// Key pair of the server. It is regenerated at every start and only serves to exchange the session
/// key.
pub struct ServerKey {
    private: PrivateKey,
    pub public_der: Vec<u8>,
}

impl ServerKey {
    /// Key length in bits. The client accepts the key sent along in any size, so the traditional
    /// length of 1024 bits is not used.
    pub const BITS: usize = 3072;

    /// Takes up to a few seconds depending on the machine, so it belongs in a thread of its own.
    pub fn generate() -> Result<Self, String> {
        Self::generate_with(Self::BITS)
    }

    fn generate_with(bits: usize) -> Result<Self, String> {
        let private = PrivateKey::new(&mut rand::rng(), bits).map_err(|e| e.to_string())?;
        let public_der = private.to_public_key().to_public_key_der().map_err(|e| e.to_string())?.as_bytes().to_vec();
        Ok(Self { private, public_der })
    }

    pub fn decrypt(&self, data: &[u8]) -> Option<Vec<u8>> {
        self.private.decrypt(Pkcs1v15Encrypt, data).ok()
    }
}

/// Server hash for the session check: SHA-1 as a signed hexadecimal number.
pub fn session_hash(secret: &[u8], public_der: &[u8]) -> String {
    let mut sha = sha1::Sha1::new();
    sha.update(secret);
    sha.update(public_der);
    signed_hex(sha.finalize().into())
}

fn signed_hex(mut digest: [u8; 20]) -> String {
    let negative = digest[0] & 0x80 != 0;
    if negative {
        let mut carry = true;
        for byte in digest.iter_mut().rev() {
            let (value, overflow) = (!*byte).overflowing_add(u8::from(carry));
            *byte = value;
            carry = overflow;
        }
    }
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let trimmed = hex.trim_start_matches('0');
    format!("{}{}", if negative { "-" } else { "" }, if trimmed.is_empty() { "0" } else { trimmed })
}

/// Signs a proxy forwarding the way Velocity does.
pub fn sign_forwarding(secret: &[u8], data: &[u8]) -> Option<[u8; 32]> {
    let mut mac = <hmac::Hmac<sha2::Sha256> as hmac::KeyInit>::new_from_slice(secret).ok()?;
    mac.update(data);
    Some(mac.finalize().into_bytes().into())
}

/// Checks the HMAC-SHA256 signature of a proxy forwarding in constant time.
pub fn verify_forwarding(secret: &[u8], signature: &[u8], data: &[u8]) -> bool {
    let Ok(mut mac) = <hmac::Hmac<sha2::Sha256> as hmac::KeyInit>::new_from_slice(secret) else {
        return false;
    };
    mac.update(data);
    mac.verify_slice(signature).is_ok()
}

/// First eight bytes of the SHA-256 of the seed, as the client expects them.
pub fn hashed_seed(seed: i64) -> i64 {
    let digest: [u8; 32] = sha2::Sha256::digest(seed.to_le_bytes()).into();
    i64::from_le_bytes(digest[..8].try_into().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_hash_matches_documented_examples() {
        // Publicly documented test values of the login procedure.
        assert_eq!(session_hash(b"Notch", b""), "4ed1f46bbe04bc756bcb17c0c7ce3e4632f06a48");
        assert_eq!(session_hash(b"jeb_", b""), "-7c9d5b0044c130109a5d7b5fb5c317c02b4e28c1");
        assert_eq!(session_hash(b"simon", b""), "88e16a1019277b15d58faf0541e11910eb756f6");
    }

    #[test]
    fn cfb8_matches_nist_vector() {
        // NIST SP 800-38A, F.3.7 (CFB8-AES128). Key and IV differ there.
        let key: [u8; 16] = 0x2b7e1516_28aed2a6_abf71588_09cf4f3cu128.to_be_bytes();
        let iv: [u8; 16] = 0x00010203_04050607_08090a0b_0c0d0e0fu128.to_be_bytes();
        let plain = [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93, 0x17, 0x2a, 0xae, 0x2d,
        ];
        let expected = [
            0x3b, 0x79, 0x42, 0x4c, 0x9c, 0x0d, 0xd4, 0x36, 0xba, 0xce, 0x9e, 0x0e, 0xd4, 0x58, 0x6a, 0x4f, 0x32, 0xb9,
        ];
        let mut enc = Encryptor::new(&key);
        enc.iv = iv;
        let mut data = plain;
        enc.apply(&mut data);
        assert_eq!(data, expected);
        let mut dec = Decryptor::new(&key);
        dec.iv = iv;
        dec.apply(&mut data);
        assert_eq!(data, plain);
    }

    #[test]
    fn streams_survive_arbitrary_splits() {
        let secret: [u8; 16] = rand::random();
        let original: Vec<u8> = (0..4001u32).map(|i| (i * 31 % 251) as u8).collect();
        let mut data = original.clone();
        let mut enc = Encryptor::new(&secret);
        for part in data.chunks_mut(333) {
            enc.apply(part);
        }
        assert_ne!(data, original);
        let mut dec = Decryptor::new(&secret);
        for part in data.chunks_mut(17) {
            dec.apply(part);
        }
        assert_eq!(data, original);
    }

    #[test]
    fn key_exchange_and_forwarding_signature() {
        use rsa::pkcs8::DecodePublicKey;
        let key = ServerKey::generate().unwrap();
        let public = rsa::PublicKey::from_public_key_der(&key.public_der).unwrap();
        let secret = [7u8; 16];
        let sealed = public.encrypt(&mut rand::rng(), Pkcs1v15Encrypt, &secret).unwrap();
        assert_eq!(key.decrypt(&sealed).as_deref(), Some(&secret[..]));
        assert_eq!(key.decrypt(&[0; 5]), None);

        let signature = sign_forwarding(b"secret", b"data").unwrap();
        assert!(verify_forwarding(b"secret", &signature, b"data"));
        assert!(!verify_forwarding(b"wrong", &signature, b"data"));
        assert!(!verify_forwarding(b"secret", &signature, b"Data"));
    }
}
