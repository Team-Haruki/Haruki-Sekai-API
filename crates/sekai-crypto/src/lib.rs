//! The game API's body codec: MessagePack encrypted with AES-128-CBC and
//! PKCS7 padding (whole buffers, or streamed through [`DecryptReader`]), and
//! the MessagePack -> ordered JSON conversion shared by the client and the
//! master decoder.

use aes::Aes128;
use cbc::cipher::{block_padding::NoPadding, BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use indexmap::IndexMap;
use rmp_serde as rmps;
use serde::{Deserialize, Serialize};

/// A codec failure. Each variant's text is the text of the application error
/// it maps to (`Crypto` -> crypto error, `Decode` -> upstream data error,
/// `Encode` -> parse error, `Io` -> IO error), so the messages that reach logs
/// and responses did not change when the codec moved here.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Bad key/IV, ciphertext or padding.
    #[error("Crypto error: {0}")]
    Crypto(String),
    /// The plaintext is not the MessagePack that was expected.
    #[error("Upstream data error: {0}")]
    Decode(String),
    /// A value could not be encoded as MessagePack.
    #[error("Parse error: {0}")]
    Encode(String),
    /// Reading or writing a stream failed.
    #[error("IO error: {0}")]
    Io(String),
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}

fn decode_error(e: impl std::fmt::Display) -> Error {
    Error::Decode(format!("MsgPack decode error: {}", e))
}

type Aes128CbcEnc = cbc::Encryptor<Aes128>;
type Aes128CbcDec = cbc::Decryptor<Aes128>;

#[derive(Clone)]
pub struct SekaiCryptor {
    key: [u8; 16],
    iv: [u8; 16],
}

impl SekaiCryptor {
    pub fn from_hex(key_hex: &str, iv_hex: &str) -> Result<Self, Error> {
        let key = hex::decode(key_hex)
            .map_err(|e| Error::Crypto(format!("Invalid AES key hex: {}", e)))?;
        let iv =
            hex::decode(iv_hex).map_err(|e| Error::Crypto(format!("Invalid AES IV hex: {}", e)))?;
        if key.len() != 16 {
            return Err(Error::Crypto(format!(
                "Invalid key length: got {}, want 16",
                key.len()
            )));
        }
        if iv.len() != 16 {
            return Err(Error::Crypto(format!(
                "Invalid IV length: got {}, want 16",
                iv.len()
            )));
        }
        let mut key_arr = [0u8; 16];
        let mut iv_arr = [0u8; 16];
        key_arr.copy_from_slice(&key);
        iv_arr.copy_from_slice(&iv);

        Ok(Self {
            key: key_arr,
            iv: iv_arr,
        })
    }

    pub fn pack<T: Serialize>(&self, data: &T) -> Result<Vec<u8>, Error> {
        let msgpack_data = rmps::to_vec(data)
            .map_err(|e| Error::Encode(format!("MsgPack encode error: {}", e)))?;
        let padded = pkcs7_pad(&msgpack_data, 16);
        let encryptor = Aes128CbcEnc::new(&self.key.into(), &self.iv.into());
        let encrypted = encryptor.encrypt_padded_vec::<NoPadding>(&padded);
        Ok(encrypted)
    }

    pub fn pack_bytes(&self, data: &[u8]) -> Result<Vec<u8>, Error> {
        if data.is_empty() {
            return Err(Error::Crypto("Content cannot be empty".to_string()));
        }
        let padded = pkcs7_pad(data, 16);
        let encryptor = Aes128CbcEnc::new(&self.key.into(), &self.iv.into());
        let encrypted = encryptor.encrypt_padded_vec::<NoPadding>(&padded);
        Ok(encrypted)
    }

    pub fn unpack<T: for<'de> Deserialize<'de>>(&self, data: &[u8]) -> Result<T, Error> {
        let plain = self.decrypt_msgpack(data)?;
        rmps::from_slice(&plain).map_err(decode_error)
    }

    pub fn unpack_ordered(
        &self,
        data: &[u8],
    ) -> Result<IndexMap<String, serde_json::Value>, Error> {
        let unpadded = self.decrypt_msgpack(data)?;
        let result = msgpack_to_ordered_value(&unpadded)?;
        match result {
            serde_json::Value::Object(map) => {
                let ordered: IndexMap<String, serde_json::Value> = map.into_iter().collect();
                Ok(ordered)
            }
            _ => Err(Error::Decode("Expected object at top level".to_string())),
        }
    }

    /// Decrypt a whole ciphertext and strip its padding: the MessagePack
    /// plaintext. Every buffered decode ([`Self::unpack`],
    /// [`Self::unpack_ordered`], [`Self::unpack_value`]) goes through it.
    pub fn decrypt_msgpack(&self, data: &[u8]) -> Result<Vec<u8>, Error> {
        if data.is_empty() {
            return Err(Error::Crypto("Content cannot be empty".to_string()));
        }
        if !data.len().is_multiple_of(16) {
            return Err(Error::Crypto(
                "Content length is not a multiple of AES block size".to_string(),
            ));
        }
        let decryptor = Aes128CbcDec::new(&self.key.into(), &self.iv.into());
        let mut buf = data.to_vec();
        let decrypted = decryptor
            .decrypt_padded::<NoPadding>(&mut buf)
            .map_err(|e| Error::Crypto(format!("Decryption failed: {}", e)))?;
        // Drop the padding in place instead of allocating a second full buffer.
        let plain_len = decrypted.len() - pkcs7_padding_len(decrypted)?;
        buf.truncate(plain_len);
        Ok(buf)
    }

    /// Wrap a ciphertext reader in a [`DecryptReader`] that yields the
    /// AES-128-CBC + PKCS7 plaintext incrementally (64 KiB of ciphertext in
    /// flight, one block carried between chunks). Used for master-data blobs,
    /// whose full-buffer decode would otherwise cost several times the
    /// payload size.
    pub fn decrypt_reader<R: std::io::Read>(&self, reader: R) -> DecryptReader<R> {
        DecryptReader {
            inner: reader,
            decryptor: Aes128CbcDec::new(&self.key.into(), &self.iv.into()),
            chunk: vec![0u8; DECRYPT_CHUNK],
            out: Vec::with_capacity(DECRYPT_CHUNK),
            pos: 0,
            carry: None,
            eof: false,
        }
    }

    /// Decrypt `reader` into `writer` through [`Self::decrypt_reader`];
    /// returns the plaintext length.
    pub fn decrypt_stream<R: std::io::Read, W: std::io::Write>(
        &self,
        reader: R,
        mut writer: W,
    ) -> Result<u64, Error> {
        let mut reader = self.decrypt_reader(reader);
        let n = std::io::copy(&mut reader, &mut writer)?;
        writer.flush()?;
        Ok(n)
    }

    pub fn unpack_value(&self, data: &[u8]) -> Result<serde_json::Value, Error> {
        let plain = self.decrypt_msgpack(data)?;
        msgpack_to_ordered_value(&plain)
    }
}

const DECRYPT_CHUNK: usize = 64 * 1024;

/// Streaming AES-128-CBC + PKCS7 decryptor over any `Read`. The final block
/// is only unpadded once the source reports EOF, so the plaintext boundary is
/// exact without knowing the payload length up front. Malformed input
/// (length not a block multiple, bad padding, empty payload) surfaces as an
/// `InvalidData` I/O error.
pub struct DecryptReader<R> {
    inner: R,
    decryptor: Aes128CbcDec,
    chunk: Vec<u8>,
    out: Vec<u8>,
    pos: usize,
    carry: Option<[u8; 16]>,
    eof: bool,
}

impl<R: std::io::Read> DecryptReader<R> {
    fn refill(&mut self) -> std::io::Result<()> {
        use cipher::Block;
        use std::io::{Error, ErrorKind};
        self.out.clear();
        self.pos = 0;
        let n = read_fill(&mut self.inner, &mut self.chunk)?;
        if n == 0 {
            self.eof = true;
            let Some(last) = self.carry.take() else {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "Content cannot be empty",
                ));
            };
            let unpadded = pkcs7_unpad(&last)
                .map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
            self.out.extend_from_slice(unpadded);
            return Ok(());
        }
        if n % 16 != 0 {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "Content length is not a multiple of AES block size",
            ));
        }
        for block in self.chunk[..n].as_chunks_mut::<16>().0 {
            self.decryptor
                .decrypt_block(<&mut Block<Aes128CbcDec>>::from(block));
        }
        if let Some(prev) = self.carry.take() {
            self.out.extend_from_slice(&prev);
        }
        self.out.extend_from_slice(&self.chunk[..n - 16]);
        let mut last = [0u8; 16];
        last.copy_from_slice(&self.chunk[n - 16..n]);
        self.carry = Some(last);
        Ok(())
    }
}

impl<R: std::io::Read> std::io::Read for DecryptReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.pos == self.out.len() {
            if self.eof {
                return Ok(0);
            }
            self.refill()?;
        }
        let n = buf.len().min(self.out.len() - self.pos);
        buf[..n].copy_from_slice(&self.out[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Read until `buf` is full or the reader hits EOF; returns the byte count.
pub fn read_fill<R: std::io::Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn pkcs7_pad(data: &[u8], block_size: usize) -> Vec<u8> {
    let padding_len = block_size - (data.len() % block_size);
    let mut padded = data.to_vec();
    padded.extend(std::iter::repeat_n(padding_len as u8, padding_len));
    padded
}

fn pkcs7_padding_len(data: &[u8]) -> Result<usize, Error> {
    if data.is_empty() {
        return Err(Error::Crypto("Empty data for unpadding".to_string()));
    }
    let padding_len = data[data.len() - 1] as usize;
    if padding_len == 0 || padding_len > 16 || padding_len > data.len() {
        return Err(Error::Crypto("Invalid PKCS7 padding".to_string()));
    }
    for &byte in &data[data.len() - padding_len..] {
        if byte != padding_len as u8 {
            return Err(Error::Crypto("Invalid PKCS7 padding bytes".to_string()));
        }
    }
    Ok(padding_len)
}

fn pkcs7_unpad(data: &[u8]) -> Result<&[u8], Error> {
    let padding_len = pkcs7_padding_len(data)?;
    Ok(&data[..data.len() - padding_len])
}

fn msgpack_to_ordered_value(data: &[u8]) -> Result<serde_json::Value, Error> {
    decode_msgpack_value(data)
}

/// Decode a MessagePack byte buffer into an ordered `serde_json::Value`.
///
/// Uses rmpv's borrowing reader (`read_value_ref`) so the intermediate rmpv
/// tree borrows strings/binaries from `data` instead of allocating owned copies
/// for them, halving the decode-time allocations versus `read_value`. Semantics
/// are identical to the owned path: integer map keys are stringified and
/// binary/ext payloads are base64-encoded. Shared by the crypto and Nuverse
/// master restore paths.
pub fn decode_msgpack_value(data: &[u8]) -> Result<serde_json::Value, Error> {
    let mut reader: &[u8] = data;
    let value = rmpv::decode::read_value_ref(&mut reader).map_err(decode_error)?;
    rmpv_ref_to_json(value)
}

/// Convert an owned rmpv value with the same semantics as
/// [`decode_msgpack_value`] (stringified integer keys, base64 binaries).
pub fn msgpack_value_to_json(value: &rmpv::Value) -> Result<serde_json::Value, Error> {
    rmpv_ref_to_json(value.as_ref())
}

fn rmpv_ref_to_json(value: rmpv::ValueRef) -> Result<serde_json::Value, Error> {
    use rmpv::ValueRef;
    use serde_json::Map;
    use serde_json::Value as JsonValue;
    match value {
        ValueRef::Nil => Ok(JsonValue::Null),
        ValueRef::Boolean(b) => Ok(JsonValue::Bool(b)),
        ValueRef::Integer(i) => {
            if let Some(n) = i.as_i64() {
                Ok(JsonValue::Number(n.into()))
            } else if let Some(n) = i.as_u64() {
                Ok(JsonValue::Number(n.into()))
            } else {
                Ok(JsonValue::Null)
            }
        }
        ValueRef::F32(f) => serde_json::Number::from_f64(f as f64)
            .map(JsonValue::Number)
            .ok_or_else(|| Error::Decode("Invalid float".to_string())),
        ValueRef::F64(f) => serde_json::Number::from_f64(f)
            .map(JsonValue::Number)
            .ok_or_else(|| Error::Decode("Invalid float".to_string())),
        ValueRef::String(s) => Ok(JsonValue::String(
            s.as_str().unwrap_or_default().to_string(),
        )),
        ValueRef::Binary(b) => Ok(JsonValue::String(base64_encode(b))),
        ValueRef::Array(arr) => {
            let json_arr: Result<Vec<JsonValue>, _> =
                arr.into_iter().map(rmpv_ref_to_json).collect();
            Ok(JsonValue::Array(json_arr?))
        }
        ValueRef::Map(map) => {
            let mut json_map = Map::new();
            for (k, v) in map {
                let key = match k {
                    ValueRef::String(s) => s.as_str().unwrap_or_default().to_string(),
                    ValueRef::Integer(i) => i.to_string(),
                    _ => continue,
                };
                json_map.insert(key, rmpv_ref_to_json(v)?);
            }
            Ok(JsonValue::Object(json_map))
        }
        ValueRef::Ext(_, data) => Ok(JsonValue::String(base64_encode(data))),
    }
}

fn base64_encode(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_pkcs7_padding() {
        let data = b"hello";
        let padded = pkcs7_pad(data, 16);
        assert_eq!(padded.len(), 16);
        assert_eq!(padded[5..], [11u8; 11]);
        let unpadded = pkcs7_unpad(&padded).unwrap();
        assert_eq!(unpadded, data);
    }
    #[test]
    fn test_cryptor_roundtrip() {
        let key_hex = "00112233445566778899aabbccddeeff";
        let iv_hex = "ffeeddccbbaa99887766554433221100";
        let cryptor = SekaiCryptor::from_hex(key_hex, iv_hex).unwrap();
        let original = serde_json::json!({
            "test": "value",
            "number": 42
        });
        let packed = cryptor.pack(&original).unwrap();
        let unpacked: serde_json::Value = cryptor.unpack(&packed).unwrap();
        assert_eq!(original, unpacked);
    }

    #[test]
    fn decode_msgpack_value_stringifies_int_keys_and_base64s_binary() {
        use rmpv::Value as RV;
        // A map with integer keys, a nested array, a string key, and a binary value.
        let value = RV::Map(vec![
            (RV::from(0i64), RV::from("alpha")),
            (
                RV::from(1i64),
                RV::Array(vec![RV::from(10i64), RV::from(20i64)]),
            ),
            (RV::from("name"), RV::from("bob")),
            (RV::from("bin"), RV::Binary(vec![0xDE, 0xAD])),
        ]);
        let mut buf = Vec::new();
        rmpv::encode::write_value(&mut buf, &value).unwrap();

        let decoded = decode_msgpack_value(&buf).unwrap();
        // Integer keys are stringified (matches the rmpv path semantics).
        assert_eq!(decoded["0"], serde_json::json!("alpha"));
        assert_eq!(decoded["1"], serde_json::json!([10, 20]));
        assert_eq!(decoded["name"], serde_json::json!("bob"));
        // Binary is base64-encoded.
        assert_eq!(decoded["bin"], serde_json::json!("3q0="));
    }

    #[test]
    fn decrypt_msgpack_truncates_padding_and_roundtrips() {
        let cryptor = SekaiCryptor::from_hex(
            "00112233445566778899aabbccddeeff",
            "ffeeddccbbaa99887766554433221100",
        )
        .unwrap();
        let original = serde_json::json!({"a": 1, "b": [2, 3], "c": "hello"});
        let packed = cryptor.pack(&original).unwrap();
        // decrypt_msgpack must yield the exact unpadded msgpack plaintext.
        let msgpack = cryptor.decrypt_msgpack(&packed).unwrap();
        assert!(msgpack.len() < packed.len(), "padding must be stripped");
        assert_eq!(decode_msgpack_value(&msgpack).unwrap(), original);
    }

    #[test]
    fn validates_keys_ciphertext_and_padding() {
        assert!(SekaiCryptor::from_hex("zz", "00").is_err());
        assert!(SekaiCryptor::from_hex("00", "zz").is_err());
        assert!(SekaiCryptor::from_hex("00", "00000000000000000000000000000000").is_err());
        assert!(SekaiCryptor::from_hex("00000000000000000000000000000000", "00").is_err());

        let cryptor = SekaiCryptor::from_hex(
            "00112233445566778899aabbccddeeff",
            "ffeeddccbbaa99887766554433221100",
        )
        .unwrap();
        assert!(cryptor.pack_bytes(&[]).is_err());
        assert!(cryptor.unpack::<serde_json::Value>(&[]).is_err());
        assert!(cryptor.unpack::<serde_json::Value>(&[0; 3]).is_err());
        assert!(cryptor.decrypt_msgpack(&[]).is_err());
        assert!(cryptor.decrypt_msgpack(&[0; 3]).is_err());
        assert!(cryptor.unpack_value(&[]).is_err());
        assert!(cryptor.unpack_value(&[0; 3]).is_err());

        assert!(pkcs7_padding_len(&[]).is_err());
        assert!(pkcs7_padding_len(&[0]).is_err());
        assert!(pkcs7_padding_len(&[17]).is_err());
        assert!(pkcs7_padding_len(&[1, 2, 3]).is_err());
    }

    #[test]
    fn pack_bytes_and_value_decoding_cover_all_msgpack_shapes() {
        use rmpv::Value as RV;

        let cryptor = SekaiCryptor::from_hex(
            "00112233445566778899aabbccddeeff",
            "ffeeddccbbaa99887766554433221100",
        )
        .unwrap();
        let value = RV::Map(vec![
            (RV::from("nil"), RV::Nil),
            (RV::from("bool"), RV::Boolean(true)),
            (RV::from("unsigned"), RV::from(u64::MAX)),
            (RV::from("f32"), RV::F32(1.5)),
            (RV::from("f64"), RV::F64(2.5)),
            (RV::from("ext"), RV::Ext(1, vec![1, 2, 3])),
            (RV::Boolean(false), RV::from("ignored")),
        ]);
        let mut msgpack = Vec::new();
        rmpv::encode::write_value(&mut msgpack, &value).unwrap();
        let encrypted = cryptor.pack_bytes(&msgpack).unwrap();
        let decoded = cryptor.unpack_value(&encrypted).unwrap();
        assert_eq!(decoded["nil"], serde_json::Value::Null);
        assert_eq!(decoded["bool"], true);
        assert_eq!(decoded["unsigned"], serde_json::json!(u64::MAX));
        assert_eq!(decoded["f32"], 1.5);
        assert_eq!(decoded["f64"], 2.5);
        assert_eq!(decoded["ext"], "AQID");
        assert!(decoded.get("false").is_none());
    }

    #[test]
    fn decrypt_stream_matches_buffered_decrypt_across_chunk_boundaries() {
        let cryptor = SekaiCryptor::from_hex(
            "00112233445566778899aabbccddeeff",
            "ffeeddccbbaa99887766554433221100",
        )
        .unwrap();
        // Sizes straddle the 64 KiB chunk and the 16-byte block boundaries.
        for len in [1usize, 15, 16, 17, 65_520, 65_536, 65_537, 200_000] {
            let plain: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let packed = cryptor.pack_bytes(&plain).unwrap();
            let mut out = Vec::new();
            let n = cryptor
                .decrypt_stream(std::io::Cursor::new(&packed), &mut out)
                .unwrap();
            assert_eq!(n as usize, len);
            assert_eq!(out, plain, "len {len}");
            assert_eq!(out, cryptor.decrypt_msgpack(&packed).unwrap());
            // Tiny reads through the adapter must yield the same bytes.
            let mut reader = cryptor.decrypt_reader(std::io::Cursor::new(&packed));
            let mut small = Vec::new();
            let mut byte = [0u8; 3];
            loop {
                let n = std::io::Read::read(&mut reader, &mut byte).unwrap();
                if n == 0 {
                    break;
                }
                small.extend_from_slice(&byte[..n]);
            }
            assert_eq!(small, plain);
        }
        let mut out = Vec::new();
        assert!(cryptor
            .decrypt_stream(std::io::Cursor::new(&[]), &mut out)
            .is_err());
        assert!(cryptor
            .decrypt_stream(std::io::Cursor::new(&[0u8; 20]), &mut out)
            .is_err());
        assert!(cryptor
            .decrypt_stream(std::io::Cursor::new(&[0u8; 16]), &mut out)
            .is_err());
    }

    #[test]
    fn owned_msgpack_value_conversion_matches_borrowed_path() {
        use rmpv::Value as RV;
        let value = RV::Map(vec![
            (RV::from(0i64), RV::from("alpha")),
            (RV::from("bin"), RV::Binary(vec![0xDE, 0xAD])),
            (RV::from("ext"), RV::Ext(1, vec![1, 2, 3])),
        ]);
        let mut buf = Vec::new();
        rmpv::encode::write_value(&mut buf, &value).unwrap();
        assert_eq!(
            msgpack_value_to_json(&value).unwrap(),
            decode_msgpack_value(&buf).unwrap()
        );
    }

    #[test]
    fn ordered_unpack_rejects_non_object_and_invalid_msgpack() {
        let cryptor = SekaiCryptor::from_hex(
            "00112233445566778899aabbccddeeff",
            "ffeeddccbbaa99887766554433221100",
        )
        .unwrap();
        let array = cryptor.pack(&vec![1, 2, 3]).unwrap();
        assert!(cryptor.unpack_ordered(&array).is_err());
        assert!(decode_msgpack_value(&[]).is_err());
    }

    // The text of every error class is the text of the application error it
    // maps to, so moving the codec here changed no log line or response.
    #[test]
    fn error_texts_match_the_application_errors() {
        let cryptor = SekaiCryptor::from_hex(
            "00112233445566778899aabbccddeeff",
            "ffeeddccbbaa99887766554433221100",
        )
        .unwrap();
        assert_eq!(
            cryptor.decrypt_msgpack(&[]).unwrap_err(),
            Error::Crypto("Content cannot be empty".to_string())
        );
        assert_eq!(
            cryptor.unpack_value(&[0; 3]).unwrap_err().to_string(),
            "Crypto error: Content length is not a multiple of AES block size"
        );
        let not_a_map = cryptor.pack(&vec![1, 2, 3]).unwrap();
        assert_eq!(
            cryptor.unpack_ordered(&not_a_map).unwrap_err(),
            Error::Decode("Expected object at top level".to_string())
        );
        let truncated = cryptor.pack_bytes(&[0x92, 0x01]).unwrap();
        let Error::Decode(message) = cryptor.unpack::<Vec<u8>>(&truncated).unwrap_err() else {
            panic!("a msgpack decode failure is a Decode error");
        };
        assert!(message.starts_with("MsgPack decode error: "), "{message}");
        // A bad pad inside a stream keeps the crypto error's text.
        let mut bad_pad = cryptor.pack_bytes(&[0; 16]).unwrap();
        bad_pad.truncate(16);
        let err = cryptor
            .decrypt_stream(std::io::Cursor::new(&bad_pad), Vec::new())
            .unwrap_err();
        let Error::Io(message) = err else {
            panic!("a stream failure is an Io error");
        };
        assert!(
            message.starts_with("Crypto error: Invalid PKCS7 padding"),
            "{message}"
        );
    }
}
