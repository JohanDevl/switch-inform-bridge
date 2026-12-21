//! UniFi "inform" packet codec (TNBU framing, AES-CBC / AES-GCM, zlib / snappy).
//!
//! Packet layout, big endian:
//!
//! | offset | size | field                         |
//! |--------|------|-------------------------------|
//! | 0      | 4    | magic `TNBU`                  |
//! | 4      | 4    | packet version (0)            |
//! | 8      | 6    | device MAC                    |
//! | 14     | 2    | flags                         |
//! | 16     | 16   | IV                            |
//! | 32     | 4    | payload version (1 = JSON)    |
//! | 36     | 4    | payload length                |
//! | 40     | n    | payload                       |
//!
//! Flags: `0x01` encrypted, `0x02` zlib, `0x04` snappy, `0x08` AES-GCM (else AES-CBC).
//! With AES-GCM the 40-byte header is the additional authenticated data and the
//! 16-byte tag is appended to the ciphertext (and counted in the length field).

use std::io::{Read, Write};

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{
    aead::generic_array::{typenum::U16, GenericArray},
    aes::Aes128,
    AesGcm,
};
use thiserror::Error;

use crate::mac::Mac;
use crate::secret::AuthKey;

pub const MAGIC: &[u8; 4] = b"TNBU";
pub const HEADER_LEN: usize = 40;
pub const FLAG_ENCRYPTED: u16 = 0x01;
pub const FLAG_ZLIB: u16 = 0x02;
pub const FLAG_SNAPPY: u16 = 0x04;
pub const FLAG_GCM: u16 = 0x08;
/// Upper bound for a decompressed payload (protects against zip bombs).
const MAX_PLAIN: u64 = 16 * 1024 * 1024;

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
/// UniFi uses AES-128-GCM with a 16-byte nonce (the IV from the header).
type Aes128Gcm16 = AesGcm<Aes128, U16>;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CodecError {
    #[error("packet too short ({0} bytes)")]
    TooShort(usize),
    #[error("bad magic")]
    BadMagic,
    #[error("declared payload length {declared} exceeds packet ({available} bytes)")]
    BadLength { declared: usize, available: usize },
    #[error("decryption failed (wrong key or corrupted packet)")]
    Decrypt,
    #[error("decompression failed")]
    Decompress,
    #[error("payload is not valid JSON: {0}")]
    Json(String),
    #[error("encryption failed")]
    Encrypt,
}

/// Parsed TNBU header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub packet_version: u32,
    pub mac: Mac,
    pub flags: u16,
    pub iv: [u8; 16],
    pub payload_version: u32,
    pub payload_len: u32,
}

impl Header {
    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0..4].copy_from_slice(MAGIC);
        out[4..8].copy_from_slice(&self.packet_version.to_be_bytes());
        out[8..14].copy_from_slice(&self.mac.octets());
        out[14..16].copy_from_slice(&self.flags.to_be_bytes());
        out[16..32].copy_from_slice(&self.iv);
        out[32..36].copy_from_slice(&self.payload_version.to_be_bytes());
        out[36..40].copy_from_slice(&self.payload_len.to_be_bytes());
        out
    }

    pub fn parse(packet: &[u8]) -> Result<Self, CodecError> {
        if packet.len() < HEADER_LEN {
            return Err(CodecError::TooShort(packet.len()));
        }
        if &packet[0..4] != MAGIC {
            return Err(CodecError::BadMagic);
        }
        let u32_at =
            |o: usize| u32::from_be_bytes([packet[o], packet[o + 1], packet[o + 2], packet[o + 3]]);
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&packet[8..14]);
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&packet[16..32]);
        Ok(Self {
            packet_version: u32_at(4),
            mac: Mac::from_octets(mac),
            flags: u16::from_be_bytes([packet[14], packet[15]]),
            iv,
            payload_version: u32_at(32),
            payload_len: u32_at(36),
        })
    }
}

/// Cipher selection for outgoing packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cipher {
    Cbc,
    Gcm,
}

/// Encode a JSON payload with a random IV.
pub fn encode(json: &[u8], mac: Mac, key: &AuthKey, cipher: Cipher) -> Result<Vec<u8>, CodecError> {
    let mut iv = [0u8; 16];
    // Thread-local CSPRNG seeded from the OS (rand 0.10: `thread_rng()` is `rng()`).
    rand::fill(&mut iv);
    encode_with_iv(json, mac, key, cipher, iv)
}

/// Encode with an explicit IV (deterministic, used by tests and known vectors).
pub fn encode_with_iv(
    json: &[u8],
    mac: Mac,
    key: &AuthKey,
    cipher: Cipher,
    iv: [u8; 16],
) -> Result<Vec<u8>, CodecError> {
    seal_with_iv(&zlib_compress(json), mac, key, cipher, iv)
}

/// Encrypt an already-compressed (zlib) payload and frame it.
pub fn seal_with_iv(
    compressed: &[u8],
    mac: Mac,
    key: &AuthKey,
    cipher: Cipher,
    iv: [u8; 16],
) -> Result<Vec<u8>, CodecError> {
    let mut header = Header {
        packet_version: 0,
        mac,
        flags: FLAG_ENCRYPTED | FLAG_ZLIB,
        iv,
        payload_version: 1,
        payload_len: 0,
    };
    let body = match cipher {
        Cipher::Cbc => {
            let enc = Aes128CbcEnc::new(key.bytes().into(), &iv.into());
            let body = enc.encrypt_padded_vec_mut::<Pkcs7>(compressed);
            header.payload_len = u32::try_from(body.len()).map_err(|_| CodecError::Encrypt)?;
            body
        }
        Cipher::Gcm => {
            header.flags |= FLAG_GCM;
            header.payload_len =
                u32::try_from(compressed.len() + 16).map_err(|_| CodecError::Encrypt)?;
            let aad = header.to_bytes();
            let gcm = Aes128Gcm16::new(key.bytes().into());
            let nonce = GenericArray::from_slice(&iv);
            gcm.encrypt(
                nonce,
                Payload {
                    msg: compressed,
                    aad: &aad,
                },
            )
            .map_err(|_| CodecError::Encrypt)?
        }
    };
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(&header.to_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Decode a packet into its header and raw (decrypted, decompressed) payload bytes.
pub fn decode_raw(packet: &[u8], key: &AuthKey) -> Result<(Header, Vec<u8>), CodecError> {
    let header = Header::parse(packet)?;
    let declared = header.payload_len as usize;
    let available = packet.len() - HEADER_LEN;
    if declared > available {
        return Err(CodecError::BadLength {
            declared,
            available,
        });
    }
    let payload = &packet[HEADER_LEN..HEADER_LEN + declared];
    let plain = if header.flags & FLAG_ENCRYPTED != 0 {
        if header.flags & FLAG_GCM != 0 {
            let aad = &packet[..HEADER_LEN];
            let gcm = Aes128Gcm16::new(key.bytes().into());
            let nonce = GenericArray::from_slice(&header.iv);
            gcm.decrypt(nonce, Payload { msg: payload, aad })
                .map_err(|_| CodecError::Decrypt)?
        } else {
            let dec = Aes128CbcDec::new(key.bytes().into(), &header.iv.into());
            dec.decrypt_padded_vec_mut::<Pkcs7>(payload)
                .map_err(|_| CodecError::Decrypt)?
        }
    } else {
        payload.to_vec()
    };
    let data = if header.flags & FLAG_SNAPPY != 0 {
        snappy_decompress(&plain)?
    } else if header.flags & FLAG_ZLIB != 0 {
        zlib_decompress(&plain)?
    } else {
        plain
    };
    Ok((header, data))
}

/// Decode a packet into JSON.
pub fn decode(packet: &[u8], key: &AuthKey) -> Result<(Header, serde_json::Value), CodecError> {
    let (header, data) = decode_raw(packet, key)?;
    let value = serde_json::from_slice(&data).map_err(|e| CodecError::Json(e.to_string()))?;
    Ok((header, value))
}

fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    // Writing into a Vec cannot fail.
    let _ = enc.write_all(data);
    enc.finish().unwrap_or_default()
}

fn zlib_decompress(data: &[u8]) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(data)
        .take(MAX_PLAIN)
        .read_to_end(&mut out)
        .map_err(|_| CodecError::Decompress)?;
    Ok(out)
}

fn snappy_decompress(data: &[u8]) -> Result<Vec<u8>, CodecError> {
    // UniFi uses the snappy *framing* format in some firmwares and the raw block
    // format in others: try framed first, then raw.
    let mut out = Vec::new();
    if snap::read::FrameDecoder::new(data)
        .take(MAX_PLAIN)
        .read_to_end(&mut out)
        .is_ok()
        && !out.is_empty()
    {
        return Ok(out);
    }
    let len = snap::raw::decompress_len(data).map_err(|_| CodecError::Decompress)?;
    if len as u64 > MAX_PLAIN {
        return Err(CodecError::Decompress);
    }
    snap::raw::Decoder::new()
        .decompress_vec(data)
        .map_err(|_| CodecError::Decompress)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac() -> Mac {
        "02:00:00:00:00:01".parse().unwrap()
    }

    #[test]
    fn default_key_is_md5_of_ubnt() {
        assert_eq!(
            AuthKey::default_key().to_hex(),
            "ba86f2bbe107c7c57eb5f2690775c712"
        );
    }

    #[test]
    fn header_roundtrip() {
        let h = Header {
            packet_version: 0,
            mac: mac(),
            flags: 0x0b,
            iv: [7; 16],
            payload_version: 1,
            payload_len: 42,
        };
        assert_eq!(Header::parse(&h.to_bytes()).unwrap(), h);
    }

    #[test]
    fn cbc_roundtrip() {
        let key = AuthKey::default_key();
        let pkt = encode(
            br#"{"_type":"noop","interval":10}"#,
            mac(),
            &key,
            Cipher::Cbc,
        )
        .unwrap();
        let (h, v) = decode(&pkt, &key).unwrap();
        assert_eq!(h.flags, FLAG_ENCRYPTED | FLAG_ZLIB);
        assert_eq!(h.mac, mac());
        assert_eq!(v["interval"], 10);
    }

    #[test]
    fn gcm_roundtrip_and_tamper_detection() {
        let key = AuthKey::default_key();
        let mut pkt = encode(br#"{"state":2}"#, mac(), &key, Cipher::Gcm).unwrap();
        let (h, v) = decode(&pkt, &key).unwrap();
        assert_eq!(h.flags, FLAG_ENCRYPTED | FLAG_ZLIB | FLAG_GCM);
        assert_eq!(v["state"], 2);
        // The header is authenticated: flipping a MAC byte must fail.
        pkt[9] ^= 1;
        assert_eq!(decode(&pkt, &key).unwrap_err(), CodecError::Decrypt);
    }

    #[test]
    fn wrong_key_fails() {
        let pkt = encode(b"{}", mac(), &AuthKey::default_key(), Cipher::Gcm).unwrap();
        let other = AuthKey::from_hex("00112233445566778899aabbccddeeff").unwrap();
        assert!(decode(&pkt, &other).is_err());
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(
            Header::parse(b"short").unwrap_err(),
            CodecError::TooShort(5)
        );
        let mut pkt = encode(b"{}", mac(), &AuthKey::default_key(), Cipher::Cbc).unwrap();
        pkt[0] = b'X';
        assert_eq!(
            decode(&pkt, &AuthKey::default_key()).unwrap_err(),
            CodecError::BadMagic
        );
        let mut pkt = encode(b"{}", mac(), &AuthKey::default_key(), Cipher::Cbc).unwrap();
        pkt.truncate(HEADER_LEN + 3);
        assert!(matches!(
            decode(&pkt, &AuthKey::default_key()).unwrap_err(),
            CodecError::BadLength { .. }
        ));
    }

    /// Independent vector: AES-128-CBC computed with `openssl enc -aes-128-cbc`
    /// over the zlib stream produced by Python's `zlib.compress` (level 6), with
    /// the default key and IV 000102..0f. See `tests/vectors/README.md`.
    #[test]
    fn cbc_known_vector_from_openssl() {
        let v = crate::test_vectors::CBC_OPENSSL;
        let pkt = hex::decode(v.packet_hex).unwrap();
        let (h, raw) = decode_raw(&pkt, &AuthKey::default_key()).unwrap();
        assert_eq!(raw, v.json.as_bytes());
        assert_eq!(h.mac, v.mac.parse::<Mac>().unwrap());
        // Sealing the same zlib stream with the same IV must give the exact bytes.
        let iv: [u8; 16] = core::array::from_fn(|i| i as u8);
        let ours = seal_with_iv(
            &hex::decode(v.zlib_hex).unwrap(),
            v.mac.parse().unwrap(),
            &AuthKey::default_key(),
            Cipher::Cbc,
            iv,
        )
        .unwrap();
        assert_eq!(hex::encode(ours), v.packet_hex);
    }

    /// Independent vector: AES-128-GCM computed by Node.js (OpenSSL) with the
    /// 16-byte IV as nonce and the header as AAD. See `tests/vectors/README.md`.
    #[test]
    fn gcm_known_vector_from_node() {
        let v = crate::test_vectors::GCM_NODE;
        let pkt = hex::decode(v.packet_hex).unwrap();
        let (h, raw) = decode_raw(&pkt, &AuthKey::default_key()).unwrap();
        assert_eq!(h.flags, FLAG_ENCRYPTED | FLAG_ZLIB | FLAG_GCM);
        assert_eq!(raw, v.json.as_bytes());
        let iv: [u8; 16] = core::array::from_fn(|i| 0xf0 + i as u8);
        let ours = seal_with_iv(
            &hex::decode(v.zlib_hex).unwrap(),
            v.mac.parse().unwrap(),
            &AuthKey::default_key(),
            Cipher::Gcm,
            iv,
        )
        .unwrap();
        assert_eq!(hex::encode(ours), v.packet_hex);
    }

    #[test]
    fn snappy_payload_decodes() {
        let json = br#"{"_type":"noop","interval":30}"#;
        let compressed = snap::raw::Encoder::new().compress_vec(json).unwrap();
        let key = AuthKey::default_key();
        let iv = [3u8; 16];
        let enc = Aes128CbcEnc::new(key.bytes().into(), &iv.into());
        let body = enc.encrypt_padded_vec_mut::<Pkcs7>(&compressed);
        let h = Header {
            packet_version: 0,
            mac: mac(),
            flags: FLAG_ENCRYPTED | FLAG_SNAPPY,
            iv,
            payload_version: 1,
            payload_len: body.len() as u32,
        };
        let mut pkt = h.to_bytes().to_vec();
        pkt.extend_from_slice(&body);
        assert_eq!(decode(&pkt, &key).unwrap().1["interval"], 30);
    }
}
