//! [`InternalClient`]: typed calls to another node's `/internal` endpoints.
//! Every node-to-node request goes through it, so the path, the bearer, the
//! [`crate::PROTO_HEADER`] and the response shapes live in one place.
//!
//! Errors come back structured ([`CallError`]); callers word them, so each
//! keeps the messages it logged (or returned) before this client existed.

use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::dto::{
    decode_master_version, AccountPushRequest, AccountPushResult, AppIdentityRequest,
    GameStreamRequest, InternalApiRequest, InternalApiResponse, InternalImageRequest,
    LoginProbeRequest, LoginProbeResponse, VersionBodyError, VersionInfo,
};
use crate::{paths, GateReason, GAME_STATUS_HEADER, PROTO_HEADER, PROTO_VERSION};

/// Body excerpt kept from a non-2xx answer of the game-call endpoints.
const STATUS_BODY_EXCERPT_CHARS: usize = 200;

/// An error envelope (`ok: false`) a peer answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteError {
    /// `sekai_core::ErrorKind` string; empty when the peer sent none.
    pub kind: String,
    pub status: Option<u16>,
    pub message: Option<String>,
    /// The peer's login gate verdict ([`crate::GATE_HEADER`]) on a relayed
    /// game call (`sekai-api`, `sekai-image`); `None` when it sent none.
    pub gate: Option<GateReason>,
}

impl RemoteError {
    fn from_envelope(envelope: InternalApiResponse) -> Self {
        Self {
            kind: envelope.kind.unwrap_or_default(),
            status: envelope.status,
            message: envelope.message,
            gate: None,
        }
    }

    fn with_gate(mut self, gate: Option<GateReason>) -> Self {
        self.gate = gate;
        self
    }
}

/// Why a call to a peer failed.
#[derive(Debug)]
pub enum CallError {
    /// No HTTP response (connect, TLS, timeout while sending).
    Send(reqwest::Error),
    /// A non-2xx transport status: the node itself failed or refused the
    /// caller (404: endpoint disabled there, 401: wrong token). `body` is an
    /// excerpt, read only by the game-call endpoints.
    Status {
        status: StatusCode,
        body: Option<String>,
    },
    /// Reading (or, for a typed JSON read, decoding) the body failed.
    Body(reqwest::Error),
    /// The body was not the JSON this endpoint answers.
    Decode(String),
    /// The peer answered an error envelope.
    Remote(RemoteError),
}

/// The bare cause: a transport error's own text, `returned <status>`, the
/// decode error, or `<kind>: <message>` of a peer's envelope. Callers that
/// need their historical wording match on the variants instead.
impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Send(e) | CallError::Body(e) => write!(f, "{e}"),
            CallError::Status { status, .. } => write!(f, "returned {status}"),
            CallError::Decode(e) => write!(f, "invalid body: {e}"),
            CallError::Remote(remote) => write!(
                f,
                "{}: {}",
                if remote.kind.is_empty() {
                    "error"
                } else {
                    remote.kind.as_str()
                },
                remote.message.as_deref().unwrap_or("")
            ),
        }
    }
}

impl std::error::Error for CallError {}

/// A successful `POST /internal/game-stream`: the relayed (still encrypted)
/// response, to be streamed by the caller, and the game's own status.
#[derive(Debug)]
pub struct GameStream {
    pub response: Response,
    /// From [`GAME_STATUS_HEADER`]; 200 when the relay did not send it.
    pub game_status: u16,
}

/// A peer node's `/internal` API.
#[derive(Clone)]
pub struct InternalClient {
    http: reqwest::Client,
    base_url: String,
    token: String,
}

/// Never prints the bearer, only whether one is set.
impl std::fmt::Debug for InternalClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InternalClient")
            .field("base_url", &self.base_url)
            .field("token", &!self.token.is_empty())
            .finish_non_exhaustive()
    }
}

fn is_json(response: &Response) -> bool {
    response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"))
}

fn envelope_error(bytes: &[u8]) -> CallError {
    gated_envelope_error(bytes, None)
}

/// [`envelope_error`] carrying the peer's gate verdict.
fn gated_envelope_error(bytes: &[u8], gate: Option<GateReason>) -> CallError {
    match serde_json::from_slice::<InternalApiResponse>(bytes) {
        Ok(envelope) => CallError::Remote(RemoteError::from_envelope(envelope).with_gate(gate)),
        Err(e) => CallError::Decode(e.to_string()),
    }
}

impl InternalClient {
    /// `base_url` is the peer's root (a trailing `/` is ignored); `token` the
    /// bearer for the capability this client is used for. An empty token
    /// sends no `Authorization` header.
    pub fn new(http: reqwest::Client, base_url: &str, token: &str) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.to_string(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// A request to `path` on the peer with the bearer and the protocol
    /// header set.
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let mut request = self
            .http
            .request(method, format!("{}{}", self.base_url, path))
            .header(PROTO_HEADER, PROTO_VERSION);
        if !self.token.is_empty() {
            request = request.bearer_auth(&self.token);
        }
        request
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, CallError> {
        let response = request.send().await.map_err(CallError::Send)?;
        if !response.status().is_success() {
            return Err(CallError::Status {
                status: response.status(),
                body: None,
            });
        }
        Ok(response)
    }

    /// Like [`Self::send`], keeping an excerpt of a non-2xx body.
    async fn send_with_excerpt(&self, request: RequestBuilder) -> Result<Response, CallError> {
        let response = request.send().await.map_err(CallError::Send)?;
        let status = response.status();
        if !status.is_success() {
            let bytes = response.bytes().await.map_err(CallError::Body)?;
            let body = String::from_utf8_lossy(&bytes)
                .chars()
                .take(STATUS_BODY_EXCERPT_CHARS)
                .collect();
            return Err(CallError::Status {
                status,
                body: Some(body),
            });
        }
        Ok(response)
    }

    /// `POST /internal/sekai-api`: the game's JSON answer and status. An
    /// error envelope carries the peer's gate verdict
    /// ([`RemoteError::gate`]).
    pub async fn sekai_api(&self, req: &InternalApiRequest) -> Result<(JsonValue, u16), CallError> {
        let response = self
            .send_with_excerpt(self.request(Method::POST, paths::SEKAI_API).json(req))
            .await?;
        let gate = GateReason::from_headers(response.headers());
        let bytes = response.bytes().await.map_err(CallError::Body)?;
        // serde_json (preserve_order) keeps the game's key order intact.
        let envelope: InternalApiResponse =
            serde_json::from_slice(&bytes).map_err(|e| CallError::Decode(e.to_string()))?;
        if envelope.ok {
            Ok((
                envelope.data.unwrap_or(JsonValue::Null),
                envelope.status.unwrap_or(200),
            ))
        } else {
            Err(CallError::Remote(
                RemoteError::from_envelope(envelope).with_gate(gate),
            ))
        }
    }

    /// `POST /internal/sekai-image`: the image bytes. An `application/json`
    /// body on 200 is an error envelope, with the peer's gate verdict.
    pub async fn sekai_image(&self, req: &InternalImageRequest) -> Result<Vec<u8>, CallError> {
        let response = self
            .send_with_excerpt(self.request(Method::POST, paths::SEKAI_IMAGE).json(req))
            .await?;
        let json = is_json(&response);
        let gate = GateReason::from_headers(response.headers());
        let bytes = response.bytes().await.map_err(CallError::Body)?;
        if json {
            return Err(gated_envelope_error(&bytes, gate));
        }
        Ok(bytes.to_vec())
    }

    /// `POST /internal/login-probe`: the version metadata of a login on the
    /// peer's accounts (`ok` is always true in the result).
    pub async fn login_probe(&self, server: &str) -> Result<LoginProbeResponse, CallError> {
        let request = self
            .request(Method::POST, paths::LOGIN_PROBE)
            .json(&LoginProbeRequest {
                server: server.to_string(),
            });
        let probe: LoginProbeResponse = self
            .send(request)
            .await?
            .json()
            .await
            .map_err(CallError::Body)?;
        if !probe.ok {
            return Err(CallError::Remote(RemoteError {
                kind: probe.kind.unwrap_or_default(),
                status: None,
                message: probe.message,
                gate: None,
            }));
        }
        Ok(probe)
    }

    /// `POST /internal/game-stream`: the relayed response, not yet read.
    pub async fn game_stream(&self, req: &GameStreamRequest) -> Result<GameStream, CallError> {
        let response = self
            .send(self.request(Method::POST, paths::GAME_STREAM).json(req))
            .await?;
        if is_json(&response) {
            let bytes = response.bytes().await.map_err(CallError::Body)?;
            return Err(envelope_error(&bytes));
        }
        let game_status = response
            .headers()
            .get(GAME_STATUS_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(200);
        Ok(GameStream {
            response,
            game_status,
        })
    }

    /// `POST /internal/accounts`: whether the standby's stored set changed.
    pub async fn push_accounts(&self, req: &AccountPushRequest) -> Result<bool, CallError> {
        let envelope: InternalApiResponse = self
            .send(self.request(Method::POST, paths::ACCOUNTS).json(req))
            .await?
            .json()
            .await
            .map_err(CallError::Body)?;
        if !envelope.ok {
            return Err(CallError::Remote(RemoteError::from_envelope(envelope)));
        }
        Ok(envelope
            .data
            .and_then(|data| serde_json::from_value::<AccountPushResult>(data).ok())
            .is_some_and(|result| result.changed))
    }

    /// `POST /internal/app-identity`. A 200 whose body is not `ok: true`
    /// (including one that is not JSON) is a [`CallError::Remote`].
    pub async fn push_app_identity(&self, req: &AppIdentityRequest) -> Result<(), CallError> {
        let response = self
            .send(self.request(Method::POST, paths::APP_IDENTITY).json(req))
            .await?;
        let body: JsonValue = response.json().await.unwrap_or_default();
        if body.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            return Ok(());
        }
        Err(CallError::Remote(RemoteError {
            kind: body
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            status: body
                .get("status")
                .and_then(|v| v.as_u64())
                .and_then(|v| u16::try_from(v).ok()),
            message: body
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            gate: None,
        }))
    }

    /// `GET /internal/master/{server}/version`: the owner's version file.
    /// Reads both shapes the endpoint answers ([`decode_master_version`]).
    pub async fn master_version(&self, server: &str) -> Result<VersionInfo, CallError> {
        let response = self
            .send(self.request(Method::GET, &paths::master_version(server)))
            .await?;
        let bytes = response.bytes().await.map_err(CallError::Body)?;
        decode_master_version(&bytes).map_err(|e| match e {
            VersionBodyError::Decode(message) => CallError::Decode(message),
            VersionBodyError::Remote {
                kind,
                status,
                message,
            } => CallError::Remote(RemoteError {
                kind,
                status,
                message,
                gate: None,
            }),
        })
    }

    /// `GET /internal/master/{server}/bundle`: the tar response, not yet
    /// read. `compress: false` asks for the tar as it is (`Accept-Encoding:
    /// identity`). An error envelope (a JSON 200) is a [`CallError::Remote`],
    /// never handed out as a tar.
    pub async fn master_bundle(&self, server: &str, compress: bool) -> Result<Response, CallError> {
        let mut request = self.request(Method::GET, &paths::master_bundle(server));
        if !compress {
            // An explicit `identity` keeps reqwest from advertising
            // gzip/br/zstd, so the owner's CompressionLayer sends the tar as is.
            request = request.header(reqwest::header::ACCEPT_ENCODING, "identity");
        }
        let response = self.send(request).await?;
        if is_json(&response) {
            let bytes = response.bytes().await.map_err(CallError::Body)?;
            return Err(envelope_error(&bytes));
        }
        Ok(response)
    }

    /// `POST /internal/master-updated` with `notice` (the owner's
    /// `MasterUpdatedNotice`, or the registry's richer publish notice).
    pub async fn master_updated<T: Serialize + ?Sized>(&self, notice: &T) -> Result<(), CallError> {
        self.send(
            self.request(Method::POST, paths::MASTER_UPDATED)
                .json(notice),
        )
        .await
        .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_never_contains_a_token() {
        let client =
            InternalClient::new(reqwest::Client::new(), "http://peer:9999/", "s3cret-bearer");
        let debug = format!("{client:?} {client:#?}");
        assert!(!debug.contains("s3cret-bearer"), "{debug}");
        assert!(debug.contains("http://peer:9999"), "{debug}");
        assert!(debug.contains("token: true"), "{debug}");
        let anonymous = InternalClient::new(reqwest::Client::new(), "http://peer:9999", "");
        assert!(format!("{anonymous:?}").contains("token: false"));
    }
}
