//! Entry format of a stale-while-revalidate response cache.
//!
//! An entry is `<fresh_until_ms>|<json>`: the store's TTL spans freshness plus
//! the stale window, and the embedded timestamp splits the two so a read can
//! tell a fresh hit from a stale one. The format is what Redis already holds
//! on running nodes; never change it (undecodable entries read as a miss).

/// Milliseconds since the Unix epoch (0 if the clock is before it).
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// The stored form of `json`, fresh until `fresh_until_ms`.
pub fn encode_entry(fresh_until_ms: u64, json: &str) -> String {
    format!("{fresh_until_ms}|{json}")
}

/// `(fresh_until_ms, json)` of a stored entry; `None` for anything else
/// (including entries written before the timestamp prefix existed).
pub fn decode_entry(entry: &str) -> Option<(u64, &str)> {
    let (fresh_until, json) = entry.split_once('|')?;
    Some((fresh_until.parse().ok()?, json))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_round_trip_and_reject_garbage() {
        let entry = encode_entry(1_700_000_000_123, r#"{"a":"x|y"}"#);
        assert_eq!(entry, r#"1700000000123|{"a":"x|y"}"#);
        assert_eq!(
            decode_entry(&entry),
            Some((1_700_000_000_123, r#"{"a":"x|y"}"#))
        );
        assert_eq!(decode_entry(r#"{"raw":"json"}"#), None);
        assert_eq!(decode_entry("abc|{}"), None);
        assert!(now_ms() > 1_700_000_000_000);
    }
}
