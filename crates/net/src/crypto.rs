//! The crypto the box uses: AES-CBC, HMAC, X25519.

use aes::cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Aes256};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

const BLOCK: usize = 16;

/// AES-128 or AES-256, chosen by key length (the box accepts both).
enum Cipher {
    A128(Aes128),
    A256(Aes256),
}

impl Cipher {
    fn new(key: &[u8]) -> Option<Self> {
        match key.len() {
            16 => Aes128::new_from_slice(key).ok().map(Self::A128),
            32 => Aes256::new_from_slice(key).ok().map(Self::A256),
            _ => None,
        }
    }
    fn enc(&self, b: &mut [u8; BLOCK]) {
        let mut blk: Block<Aes128> = (*b).into();
        match self {
            Self::A128(c) => c.encrypt_block(&mut blk),
            Self::A256(c) => c.encrypt_block(&mut blk),
        }
        *b = blk.into();
    }
    fn dec(&self, b: &mut [u8; BLOCK]) {
        let mut blk: Block<Aes128> = (*b).into();
        match self {
            Self::A128(c) => c.decrypt_block(&mut blk),
            Self::A256(c) => c.decrypt_block(&mut blk),
        }
        *b = blk.into();
    }
}

/// AES-CBC with PKCS#7 padding.
fn cbc_encrypt(c: &Cipher, iv: &[u8; BLOCK], plain: &[u8]) -> Vec<u8> {
    let pad = BLOCK - plain.len() % BLOCK;
    let mut data = plain.to_vec();
    data.resize(plain.len() + pad, pad as u8);
    let mut prev = *iv;
    for chunk in data.chunks_exact_mut(BLOCK) {
        let mut b: [u8; BLOCK] = chunk.try_into().unwrap();
        b.iter_mut().zip(prev).for_each(|(x, p)| *x ^= p);
        c.enc(&mut b);
        chunk.copy_from_slice(&b);
        prev = b;
    }
    data
}

fn cbc_decrypt(c: &Cipher, iv: &[u8; BLOCK], data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() || data.len() % BLOCK != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    let mut prev = *iv;
    for chunk in data.chunks_exact(BLOCK) {
        let mut b: [u8; BLOCK] = chunk.try_into().unwrap();
        c.dec(&mut b);
        b.iter_mut().zip(prev).for_each(|(x, p)| *x ^= p);
        out.extend_from_slice(&b);
        prev = chunk.try_into().unwrap();
    }
    let pad = *out.last()? as usize;
    if pad == 0 || pad > BLOCK || out.len() < pad || !out[out.len() - pad..].iter().all(|&p| p as usize == pad) {
        return None;
    }
    out.truncate(out.len() - pad);
    Some(out)
}

/// Seal: random IV, sent AES-ECB-encrypted in the
/// first block, then AES-CBC/PKCS#7 ciphertext.
pub fn symmetric_encrypt(key: &[u8], plain: &[u8]) -> Option<Vec<u8>> {
    let c = Cipher::new(key)?;
    let iv: [u8; BLOCK] = rand::random();
    let mut head = iv;
    c.enc(&mut head);
    let mut out = head.to_vec();
    out.extend(cbc_encrypt(&c, &iv, plain));
    Some(out)
}

/// Open what [`symmetric_encrypt`] sealed (the IV comes first).
pub fn symmetric_decrypt(key: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    let c = Cipher::new(key)?;
    if data.len() < 2 * BLOCK {
        return None;
    }
    let mut iv: [u8; BLOCK] = data[..BLOCK].try_into().unwrap();
    c.dec(&mut iv);
    cbc_decrypt(&c, &iv, &data[BLOCK..])
}

/// AES-CBC/PKCS#7 with a caller-chosen IV (`SymmetricEncryptWithIV`), no IV in the output.
pub fn encrypt_with_iv(key: &[u8], iv: &[u8; BLOCK], plain: &[u8]) -> Option<Vec<u8>> {
    Some(cbc_encrypt(&Cipher::new(key)?, iv, plain))
}

pub fn decrypt_with_iv(key: &[u8], iv: &[u8; BLOCK], data: &[u8]) -> Option<Vec<u8>> {
    cbc_decrypt(&Cipher::new(key)?, iv, data)
}

/// 32 random bytes from the OS-seeded generator (tokens, secrets).
pub fn random_32() -> [u8; 32] {
    rand::random()
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("hmac accepts any key length");
    m.update(data);
    m.finalize().into_bytes().into()
}

pub fn hmac_md5(key: &[u8], data: &[u8]) -> [u8; 16] {
    let mut m = <Hmac<md5::Md5> as KeyInit>::new_from_slice(key).expect("hmac accepts any key length");
    m.update(data);
    m.finalize().into_bytes().into()
}

/// Key exchange: X25519, then SHA-256 of the shared secret.
pub fn key_exchange(local_secret: &[u8; 32], remote_public: &[u8; 32]) -> [u8; 32] {
    let secret = x25519_dalek::StaticSecret::from(*local_secret);
    let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(*remote_public));
    sha256(shared.as_bytes())
}

pub fn x25519_public(secret: &[u8; 32]) -> [u8; 32] {
    x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(*secret)).to_bytes()
}

/// The box sends/receives X25519 public keys XOR-masked with SHA-256(PIN).
pub fn pin_mask(pin: &str, key: &[u8; 32]) -> [u8; 32] {
    let mask = sha256(pin.as_bytes());
    std::array::from_fn(|i| key[i] ^ mask[i])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symmetric_roundtrip() {
        for klen in [16, 32] {
            let key = vec![7u8; klen];
            for n in [0, 1, 8, 15, 16, 17, 100] {
                let plain: Vec<u8> = (0..n as u8).collect();
                let enc = symmetric_encrypt(&key, &plain).unwrap();
                assert_eq!(enc.len(), (n + 16) / 16 * 16 + 16);
                assert_eq!(symmetric_decrypt(&key, &enc).unwrap(), plain);
            }
        }
    }

    #[test]
    fn key_exchange_agrees() {
        let (a, b) = ([1u8; 32], [2u8; 32]);
        assert_eq!(key_exchange(&a, &x25519_public(&b)), key_exchange(&b, &x25519_public(&a)));
    }

    /// AES-128 FIPS-197 test vector through our block wrapper.
    #[test]
    fn aes_block_vector() {
        let key: Vec<u8> = (0..16).collect();
        let mut b: [u8; 16] = std::array::from_fn(|i| (i as u8) * 0x11);
        Cipher::new(&key).unwrap().enc(&mut b);
        assert_eq!(b, [0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4, 0xc5, 0x5a]);
    }
}
