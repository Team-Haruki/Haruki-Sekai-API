//! Comparing a presented bearer token with a configured one.

/// Constant-time comparison: both sides are hashed first, so neither the
/// content nor the length of the token leaks through timing.
pub fn token_matches(presented: &str, expected: &str) -> bool {
    use sha2::Digest as _;
    let a = sha2::Sha256::digest(presented.as_bytes());
    let b = sha2::Sha256::digest(expected.as_bytes());
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_the_same_token() {
        assert!(token_matches("abc", "abc"));
        assert!(!token_matches("abc", "abd"));
        assert!(!token_matches("ab", "abc"));
        assert!(!token_matches("", "abc"));
        assert!(token_matches("", ""));
    }
}
