//! Verbindungsverschluesselung, Anmeldeschluessel und Signaturen.
//!
//! AES-128-CFB8 fuer den Datenstrom gibt der Client fest vor und ist nicht waehlbar.
//! Die Groesse des Anmeldeschluessels bestimmt dagegen der Server.

use aes::Aes128Enc;
use aes::cipher::{Block, BlockCipherEncrypt, KeyInit};
use hmac::Mac;
use rsa::pkcs8::EncodePublicKey;
use rsa::{Pkcs1v15Encrypt, PrivateKey};
use sha1::Digest;

/// Bloecke, die beim Entschluesseln gleichzeitig durch die AES-Einheit laufen.
const LANES: usize = 16;

/// Verschluesselt den ausgehenden Datenstrom. CFB8 haengt jedes Byte vom vorigen
/// Chiffrat ab und laesst sich daher in dieser Richtung nicht parallelisieren.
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
        // Gleitendes Fenster statt 16-Byte-Verschiebung pro Datenbyte.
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

/// Entschluesselt den eingehenden Datenstrom. Hier sind alle Eingabebloecke vorab
/// bekannt, deshalb werden mehrere gleichzeitig berechnet.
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

/// Schluesselpaar des Servers. Wird bei jedem Start neu erzeugt und dient nur dem
/// Austausch des Sitzungsschluessels.
pub struct ServerKey {
    private: PrivateKey,
    pub public_der: Vec<u8>,
}

impl ServerKey {
    /// Schluessellaenge in Bit. Der Client uebernimmt den mitgesendeten Schluessel in
    /// jeder Groesse, daher wird nicht die traditionelle Laenge von 1024 Bit benutzt.
    pub const BITS: usize = 3072;

    /// Dauert je nach Rechner bis zu einigen Sekunden, gehoert also in einen eigenen Thread.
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

/// Server-Hash fuer die Sitzungspruefung: SHA-1 als vorzeichenbehaftete Hexzahl.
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

/// Signiert eine Proxy-Weiterleitung, wie es Velocity tut.
pub fn sign_forwarding(secret: &[u8], data: &[u8]) -> Option<[u8; 32]> {
    let mut mac = <hmac::Hmac<sha2::Sha256> as hmac::KeyInit>::new_from_slice(secret).ok()?;
    mac.update(data);
    Some(mac.finalize().into_bytes().into())
}

/// Prueft die HMAC-SHA256-Signatur einer Proxy-Weiterleitung in konstanter Zeit.
pub fn verify_forwarding(secret: &[u8], signature: &[u8], data: &[u8]) -> bool {
    let Ok(mut mac) = <hmac::Hmac<sha2::Sha256> as hmac::KeyInit>::new_from_slice(secret) else {
        return false;
    };
    mac.update(data);
    mac.verify_slice(signature).is_ok()
}

/// Erste acht Bytes des SHA-256 ueber dem Seed, wie sie der Client erwartet.
pub fn hashed_seed(seed: i64) -> i64 {
    let digest: [u8; 32] = sha2::Sha256::digest(seed.to_le_bytes()).into();
    i64::from_le_bytes(digest[..8].try_into().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_hash_matches_documented_examples() {
        // Oeffentlich dokumentierte Pruefwerte des Anmeldeverfahrens.
        assert_eq!(session_hash(b"Notch", b""), "4ed1f46bbe04bc756bcb17c0c7ce3e4632f06a48");
        assert_eq!(session_hash(b"jeb_", b""), "-7c9d5b0044c130109a5d7b5fb5c317c02b4e28c1");
        assert_eq!(session_hash(b"simon", b""), "88e16a1019277b15d58faf0541e11910eb756f6");
    }

    #[test]
    fn cfb8_matches_nist_vector() {
        // NIST SP 800-38A, F.3.7 (CFB8-AES128). Schluessel und IV sind dort verschieden.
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

        let signature = sign_forwarding(b"geheim", b"daten").unwrap();
        assert!(verify_forwarding(b"geheim", &signature, b"daten"));
        assert!(!verify_forwarding(b"falsch", &signature, b"daten"));
        assert!(!verify_forwarding(b"geheim", &signature, b"Daten"));
    }
}
