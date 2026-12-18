//! The game API body codec lives in the `sekai-crypto` crate; re-exported
//! here so existing paths keep working. Its errors convert into `AppError`
//! (`From<sekai_crypto::Error>`).

pub use sekai_crypto::{
    decode_msgpack_value, msgpack_value_to_json, read_fill, DecryptReader, SekaiCryptor,
};
