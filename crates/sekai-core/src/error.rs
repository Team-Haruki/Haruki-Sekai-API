//! Errors of the core helpers, and the error kind strings of the
//! node-to-node wire format.

/// Failure of a core helper. Each variant carries the message, and its text
/// is the text, of the application error of the same class (the app maps
/// `Io` to its IO error, `Parse` to its parse error, `NotFound` to its
/// not-found error), so moving a helper here changed no error text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    #[error("IO error: {0}")]
    Io(String),
    #[error("Parse error: {0}")]
    Parse(String),
    #[error("Not found: {0}")]
    NotFound(String),
}

impl From<std::io::Error> for CoreError {
    fn from(e: std::io::Error) -> Self {
        CoreError::Io(e.to_string())
    }
}

/// Stable machine-readable error classes. The strings are part of the
/// `/internal` wire contract (`kind` in the forwarding envelope,
/// `src/testdata/wire/`): a remote node's failure class survives the HTTP hop
/// so the caller can classify it (failover or terminal). Never rename one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    SessionError,
    CookieExpired,
    UpgradeRequired,
    UnderMaintenance,
    SignatureError,
    NoAccount,
    NoClient,
    InvalidServerRegion,
    InvalidHttpStatus,
    Crypto,
    Parse,
    UpstreamData,
    Network,
    Database,
    Redis,
    Io,
    Auth,
    NotFound,
    Forbidden,
    Internal,
    Unknown,
}

impl ErrorKind {
    /// Every kind, in declaration order.
    pub const ALL: [ErrorKind; 21] = [
        ErrorKind::SessionError,
        ErrorKind::CookieExpired,
        ErrorKind::UpgradeRequired,
        ErrorKind::UnderMaintenance,
        ErrorKind::SignatureError,
        ErrorKind::NoAccount,
        ErrorKind::NoClient,
        ErrorKind::InvalidServerRegion,
        ErrorKind::InvalidHttpStatus,
        ErrorKind::Crypto,
        ErrorKind::Parse,
        ErrorKind::UpstreamData,
        ErrorKind::Network,
        ErrorKind::Database,
        ErrorKind::Redis,
        ErrorKind::Io,
        ErrorKind::Auth,
        ErrorKind::NotFound,
        ErrorKind::Forbidden,
        ErrorKind::Internal,
        ErrorKind::Unknown,
    ];

    /// The wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorKind::SessionError => "session_error",
            ErrorKind::CookieExpired => "cookie_expired",
            ErrorKind::UpgradeRequired => "upgrade_required",
            ErrorKind::UnderMaintenance => "under_maintenance",
            ErrorKind::SignatureError => "signature_error",
            ErrorKind::NoAccount => "no_account",
            ErrorKind::NoClient => "no_client",
            ErrorKind::InvalidServerRegion => "invalid_server_region",
            ErrorKind::InvalidHttpStatus => "invalid_http_status",
            ErrorKind::Crypto => "crypto",
            ErrorKind::Parse => "parse",
            ErrorKind::UpstreamData => "upstream_data",
            ErrorKind::Network => "network",
            ErrorKind::Database => "database",
            ErrorKind::Redis => "redis",
            ErrorKind::Io => "io",
            ErrorKind::Auth => "auth",
            ErrorKind::NotFound => "not_found",
            ErrorKind::Forbidden => "forbidden",
            ErrorKind::Internal => "internal",
            ErrorKind::Unknown => "unknown",
        }
    }

    /// The kind a wire string names; `None` for a string this build does not
    /// know (for example from a newer node).
    pub fn parse(kind: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip_and_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for kind in ErrorKind::ALL {
            assert!(seen.insert(kind.as_str()), "duplicate {}", kind.as_str());
            assert_eq!(ErrorKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(ErrorKind::parse("future_kind"), None);
    }

    #[test]
    fn io_errors_keep_their_message() {
        let io = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
        assert_eq!(CoreError::from(io), CoreError::Io("gone".to_string()));
        assert_eq!(
            CoreError::Parse("bad".into()).to_string(),
            "Parse error: bad"
        );
    }
}
