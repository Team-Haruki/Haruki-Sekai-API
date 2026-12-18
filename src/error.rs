use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use sekai_core::ErrorKind;
use thiserror::Error;

#[derive(Debug, Clone, Error)]
pub enum AppError {
    #[error("Session expired")]
    SessionError,

    #[error("Cookie expired")]
    CookieExpired,

    #[error("Upgrade required")]
    UpgradeRequired,

    #[error("Server under maintenance")]
    UnderMaintenance,

    #[error("Invalid signature")]
    SignatureError,

    #[error("No accounts configured")]
    NoAccountError,

    #[error("No client available")]
    NoClientAvailable,

    #[error("Invalid server region: {0}")]
    InvalidServerRegion(String),

    #[error("Invalid HTTP status: {0}")]
    InvalidHttpStatus(u16),

    #[error("Crypto error: {0}")]
    CryptoError(String),

    #[error("Parse error: {0}")]
    ParseError(String),

    #[error("Upstream data error: {0}")]
    UpstreamData(String),

    #[error("Network error: {0}")]
    NetworkError(String),

    #[error("Database error: {0}")]
    DatabaseError(String),

    #[error("Redis error: {0}")]
    RedisError(String),

    #[error("IO error: {0}")]
    IoError(String),

    #[error("Authentication error: {0}")]
    AuthError(String),

    #[error("Not found: {0}")]
    NotFound(String),

    #[error("Forbidden: {0}")]
    Forbidden(String),

    #[error("Internal error: {0}")]
    Internal(String),

    #[error("Unknown error: status={status}, body={body}")]
    Unknown { status: u16, body: String },
}

impl AppError {
    /// Stable machine-readable tag for this error, used by the internal
    /// upstream-forwarding envelope so a remote node's failure class survives
    /// the HTTP hop and the primary can classify it (failover vs terminal).
    pub fn kind(&self) -> &'static str {
        self.error_kind().as_str()
    }

    /// The wire class of this error (`sekai_core::ErrorKind`).
    pub fn error_kind(&self) -> ErrorKind {
        match self {
            AppError::SessionError => ErrorKind::SessionError,
            AppError::CookieExpired => ErrorKind::CookieExpired,
            AppError::UpgradeRequired => ErrorKind::UpgradeRequired,
            AppError::UnderMaintenance => ErrorKind::UnderMaintenance,
            AppError::SignatureError => ErrorKind::SignatureError,
            AppError::NoAccountError => ErrorKind::NoAccount,
            AppError::NoClientAvailable => ErrorKind::NoClient,
            AppError::InvalidServerRegion(_) => ErrorKind::InvalidServerRegion,
            AppError::InvalidHttpStatus(_) => ErrorKind::InvalidHttpStatus,
            AppError::CryptoError(_) => ErrorKind::Crypto,
            AppError::ParseError(_) => ErrorKind::Parse,
            AppError::UpstreamData(_) => ErrorKind::UpstreamData,
            AppError::NetworkError(_) => ErrorKind::Network,
            AppError::DatabaseError(_) => ErrorKind::Database,
            AppError::RedisError(_) => ErrorKind::Redis,
            AppError::IoError(_) => ErrorKind::Io,
            AppError::AuthError(_) => ErrorKind::Auth,
            AppError::NotFound(_) => ErrorKind::NotFound,
            AppError::Forbidden(_) => ErrorKind::Forbidden,
            AppError::Internal(_) => ErrorKind::Internal,
            AppError::Unknown { .. } => ErrorKind::Unknown,
        }
    }

    /// Reconstruct an error from an envelope `(kind, status, message)` triple.
    /// Inverse of `kind()` up to message contents; an unrecognized kind (e.g.
    /// from a newer remote node) degrades to `Internal` rather than failing.
    pub fn from_kind(kind: &str, status: Option<u16>, message: String) -> Self {
        let Some(parsed) = ErrorKind::parse(kind) else {
            return AppError::Internal(format!("unrecognized error kind '{kind}': {message}"));
        };
        match parsed {
            ErrorKind::SessionError => AppError::SessionError,
            ErrorKind::CookieExpired => AppError::CookieExpired,
            ErrorKind::UpgradeRequired => AppError::UpgradeRequired,
            ErrorKind::UnderMaintenance => AppError::UnderMaintenance,
            ErrorKind::SignatureError => AppError::SignatureError,
            ErrorKind::NoAccount => AppError::NoAccountError,
            ErrorKind::NoClient => AppError::NoClientAvailable,
            ErrorKind::InvalidServerRegion => AppError::InvalidServerRegion(message),
            ErrorKind::InvalidHttpStatus => AppError::InvalidHttpStatus(status.unwrap_or(0)),
            ErrorKind::Crypto => AppError::CryptoError(message),
            ErrorKind::Parse => AppError::ParseError(message),
            ErrorKind::UpstreamData => AppError::UpstreamData(message),
            ErrorKind::Network => AppError::NetworkError(message),
            ErrorKind::Database => AppError::DatabaseError(message),
            ErrorKind::Redis => AppError::RedisError(message),
            ErrorKind::Io => AppError::IoError(message),
            ErrorKind::Auth => AppError::AuthError(message),
            ErrorKind::NotFound => AppError::NotFound(message),
            ErrorKind::Forbidden => AppError::Forbidden(message),
            ErrorKind::Internal => AppError::Internal(message),
            ErrorKind::Unknown => AppError::Unknown {
                status: status.unwrap_or(0),
                body: message,
            },
        }
    }

    pub fn status_code(&self) -> StatusCode {
        match self {
            AppError::SessionError | AppError::CookieExpired => StatusCode::FORBIDDEN,
            AppError::UpgradeRequired => StatusCode::UPGRADE_REQUIRED,
            AppError::UnderMaintenance => StatusCode::SERVICE_UNAVAILABLE,
            AppError::InvalidServerRegion(_) | AppError::ParseError(_) => StatusCode::BAD_REQUEST,
            // Upstream-fault classes: the game server (or the path to it) broke,
            // not this service — surface as 502 so callers don't misattribute.
            AppError::UpstreamData(_)
            | AppError::NetworkError(_)
            | AppError::InvalidHttpStatus(_)
            | AppError::Unknown { .. } => StatusCode::BAD_GATEWAY,
            AppError::AuthError(_) => StatusCode::UNAUTHORIZED,
            AppError::NotFound(_) => StatusCode::NOT_FOUND,
            AppError::Forbidden(_) => StatusCode::FORBIDDEN,
            AppError::NoClientAvailable | AppError::NoAccountError => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

#[derive(Debug, serde::Serialize)]
pub struct ApiErrorResponse {
    pub result: &'static str,
    pub status: u16,
    pub message: String,
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let body = ApiErrorResponse {
            result: "failed",
            status: status.as_u16(),
            message: self.to_string(),
        };
        match sonic_rs::to_string(&body) {
            Ok(json) => (status, [("content-type", "application/json")], json).into_response(),
            // Keep the HTTP status consistent with the fallback body's status.
            Err(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                [("content-type", "application/json")],
                r#"{"result":"failed","status":500,"message":"Internal error"}"#.to_string(),
            )
                .into_response(),
        }
    }
}

impl From<reqwest::Error> for AppError {
    fn from(e: reqwest::Error) -> Self {
        AppError::NetworkError(e.to_string())
    }
}

impl From<sea_orm::DbErr> for AppError {
    fn from(e: sea_orm::DbErr) -> Self {
        AppError::DatabaseError(e.to_string())
    }
}

impl From<redis::RedisError> for AppError {
    fn from(e: redis::RedisError) -> Self {
        AppError::RedisError(e.to_string())
    }
}

impl From<sonic_rs::Error> for AppError {
    fn from(e: sonic_rs::Error) -> Self {
        AppError::ParseError(e.to_string())
    }
}

impl From<rmp_serde::decode::Error> for AppError {
    fn from(e: rmp_serde::decode::Error) -> Self {
        // Decoding an upstream game-server response that failed to deserialize:
        // the upstream payload is at fault, not the API caller.
        AppError::UpstreamData(format!("MsgPack decode error: {}", e))
    }
}

impl From<rmp_serde::encode::Error> for AppError {
    fn from(e: rmp_serde::encode::Error) -> Self {
        AppError::ParseError(format!("MsgPack encode error: {}", e))
    }
}

/// Each core error class maps onto the application error it was before the
/// helper moved to `sekai-core`, with the same message.
impl From<sekai_core::CoreError> for AppError {
    fn from(e: sekai_core::CoreError) -> Self {
        match e {
            sekai_core::CoreError::Io(message) => AppError::IoError(message),
            sekai_core::CoreError::Parse(message) => AppError::ParseError(message),
            sekai_core::CoreError::NotFound(message) => AppError::NotFound(message),
        }
    }
}

/// Each codec error class maps onto the application error it was before the
/// codec moved to `sekai-crypto`, with the same message.
impl From<sekai_crypto::Error> for AppError {
    fn from(e: sekai_crypto::Error) -> Self {
        match e {
            sekai_crypto::Error::Crypto(message) => AppError::CryptoError(message),
            sekai_crypto::Error::Decode(message) => AppError::UpstreamData(message),
            sekai_crypto::Error::Encode(message) => AppError::ParseError(message),
            sekai_crypto::Error::Io(message) => AppError::IoError(message),
        }
    }
}

/// A peer's error envelope (`sekai_internal::RemoteError`): the error of
/// the kind it names ([`AppError::from_kind`]), so the failure class survives
/// the node-to-node hop.
impl From<sekai_internal::RemoteError> for AppError {
    fn from(e: sekai_internal::RemoteError) -> Self {
        AppError::from_kind(&e.kind, e.status, e.message.unwrap_or_default())
    }
}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        AppError::IoError(e.to_string())
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, num_enum::TryFromPrimitive, num_enum::IntoPrimitive,
)]
#[repr(u16)]
pub enum SekaiHttpStatus {
    Ok = 200,
    ClientError = 400,
    SessionError = 403,
    NotFound = 404,
    Conflict = 409,
    GameUpgrade = 426,
    ServerError = 500,
    UnderMaintenance = 503,
}

impl SekaiHttpStatus {
    pub fn from_code(code: u16) -> Result<Self, AppError> {
        Self::try_from(code).map_err(|_| AppError::InvalidHttpStatus(code))
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;

    use super::*;

    #[test]
    fn error_kinds_round_trip_through_internal_envelope() {
        let cases = [
            ("session_error", None),
            ("cookie_expired", None),
            ("upgrade_required", None),
            ("under_maintenance", None),
            ("signature_error", None),
            ("no_account", None),
            ("no_client", None),
            ("invalid_server_region", None),
            ("invalid_http_status", Some(418)),
            ("crypto", None),
            ("parse", None),
            ("upstream_data", None),
            ("network", None),
            ("database", None),
            ("redis", None),
            ("io", None),
            ("auth", None),
            ("not_found", None),
            ("forbidden", None),
            ("internal", None),
            ("unknown", Some(520)),
        ];

        for (kind, status) in cases {
            let error = AppError::from_kind(kind, status, "detail".to_string());
            assert_eq!(error.kind(), kind);
        }

        assert!(matches!(
            AppError::from_kind("future_kind", None, "detail".to_string()),
            AppError::Internal(message) if message.contains("future_kind")
        ));
    }

    // A core helper's error becomes the application error of the same class
    // with the same message, so moving a helper changed no response body.
    #[test]
    fn core_errors_map_to_the_same_app_errors() {
        use sekai_core::CoreError;
        let core = CoreError::Io("version file: gone".to_string());
        let text = core.to_string();
        let io = AppError::from(core);
        assert!(matches!(&io, AppError::IoError(m) if m == "version file: gone"));
        assert_eq!(io.to_string(), "IO error: version file: gone");
        assert_eq!(io.to_string(), text);
        assert!(matches!(
            AppError::from(CoreError::Parse("p".to_string())),
            AppError::ParseError(m) if m == "p"
        ));
        assert!(matches!(
            AppError::from(CoreError::NotFound("master directory is empty".to_string())),
            AppError::NotFound(m) if m == "master directory is empty"
        ));
    }

    #[test]
    fn codec_errors_map_to_the_same_app_errors() {
        use sekai_crypto::Error;
        for (error, kind) in [
            (Error::Crypto("c".to_string()), "crypto"),
            (Error::Decode("d".to_string()), "upstream_data"),
            (Error::Encode("e".to_string()), "parse"),
            (Error::Io("i".to_string()), "io"),
        ] {
            let text = error.to_string();
            let app = AppError::from(error);
            assert_eq!(app.kind(), kind);
            assert_eq!(app.to_string(), text);
        }
    }

    #[test]
    fn errors_map_to_expected_http_status_classes() {
        let cases = [
            (AppError::SessionError, StatusCode::FORBIDDEN),
            (AppError::CookieExpired, StatusCode::FORBIDDEN),
            (AppError::UpgradeRequired, StatusCode::UPGRADE_REQUIRED),
            (AppError::UnderMaintenance, StatusCode::SERVICE_UNAVAILABLE),
            (
                AppError::InvalidServerRegion("xx".to_string()),
                StatusCode::BAD_REQUEST,
            ),
            (
                AppError::ParseError("bad".to_string()),
                StatusCode::BAD_REQUEST,
            ),
            (
                AppError::UpstreamData("bad".to_string()),
                StatusCode::BAD_GATEWAY,
            ),
            (
                AppError::NetworkError("down".to_string()),
                StatusCode::BAD_GATEWAY,
            ),
            (AppError::InvalidHttpStatus(599), StatusCode::BAD_GATEWAY),
            (
                AppError::Unknown {
                    status: 599,
                    body: "bad".to_string(),
                },
                StatusCode::BAD_GATEWAY,
            ),
            (
                AppError::AuthError("bad".to_string()),
                StatusCode::UNAUTHORIZED,
            ),
            (
                AppError::NotFound("missing".to_string()),
                StatusCode::NOT_FOUND,
            ),
            (AppError::Forbidden("no".to_string()), StatusCode::FORBIDDEN),
            (AppError::NoClientAvailable, StatusCode::SERVICE_UNAVAILABLE),
            (AppError::NoAccountError, StatusCode::SERVICE_UNAVAILABLE),
            (
                AppError::Internal("boom".to_string()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];

        for (error, status) in cases {
            assert_eq!(error.status_code(), status, "{}", error.kind());
        }
    }

    #[tokio::test]
    async fn into_response_returns_consistent_json_error() {
        let response = AppError::NotFound("music 42".to_string()).into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.headers()["content-type"], "application/json");

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = sonic_rs::from_slice(&body).unwrap();
        assert_eq!(json["result"], "failed");
        assert_eq!(json["status"], 404);
        assert_eq!(json["message"], "Not found: music 42");
    }

    #[test]
    fn external_errors_preserve_their_failure_class() {
        let io_error = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
        assert!(matches!(AppError::from(io_error), AppError::IoError(_)));

        let db_error = sea_orm::DbErr::Custom("db down".to_string());
        assert!(matches!(
            AppError::from(db_error),
            AppError::DatabaseError(_)
        ));

        let redis_error =
            redis::RedisError::from((redis::ErrorKind::InvalidClientConfig, "bad value"));
        assert!(matches!(
            AppError::from(redis_error),
            AppError::RedisError(_)
        ));

        let json_error = sonic_rs::from_str::<serde_json::Value>("{").unwrap_err();
        assert!(matches!(
            AppError::from(json_error),
            AppError::ParseError(_)
        ));

        let msgpack_error = rmp_serde::from_slice::<serde_json::Value>(&[0xc1]).unwrap_err();
        assert!(matches!(
            AppError::from(msgpack_error),
            AppError::UpstreamData(_)
        ));
    }

    #[test]
    fn sekai_status_accepts_known_codes_and_rejects_unknown_ones() {
        for (code, expected) in [
            (200, SekaiHttpStatus::Ok),
            (400, SekaiHttpStatus::ClientError),
            (403, SekaiHttpStatus::SessionError),
            (404, SekaiHttpStatus::NotFound),
            (409, SekaiHttpStatus::Conflict),
            (426, SekaiHttpStatus::GameUpgrade),
            (500, SekaiHttpStatus::ServerError),
            (503, SekaiHttpStatus::UnderMaintenance),
        ] {
            assert_eq!(SekaiHttpStatus::from_code(code).unwrap(), expected);
        }
        assert!(matches!(
            SekaiHttpStatus::from_code(418),
            Err(AppError::InvalidHttpStatus(418))
        ));
    }
}
