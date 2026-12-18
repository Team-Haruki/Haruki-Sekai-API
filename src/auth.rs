//! Authentication of the public API's callers (`docs/auth.md`).
//!
//! Two [`Authenticator`]s, each switched on its own (`auth` config section,
//! resolved by `Config::auth_settings`):
//!
//! - [`SimpleJwtAuthenticator`]: `x-haruki-sekai-token`, HS256, per-server
//!   grants in the users database, Redis cache (`simple_jwt`)
//! - [`HydraAuthenticator`]: `Authorization: Bearer`, JWT access tokens of
//!   an OAuth2 server checked against its JWKS (`hydra`, `jwks`)
//!
//! [`Auth`] picks the scheme by header and never tries a presented token
//! against the other scheme. A config with both off is open mode: every
//! authenticated route is public, deliberately (a loud startup warning and
//! `/health` `auth.mode: "open"` say so). Open mode is only ever explicit
//! ([`Auth::open`], or [`Auth::from_settings`] on such a config): an
//! [`Auth`] built any other way with no scheme (`Auth::default()`,
//! `Auth::new(None, None)`) refuses every request.

use std::sync::Arc;

use axum::http::{header::AUTHORIZATION, HeaderMap, StatusCode};
use futures::future::BoxFuture;
use serde::Serialize;

pub mod hydra;
pub mod introspection;
pub mod jwks;
pub mod simple_jwt;
#[cfg(test)]
pub(crate) mod test_keys;
#[cfg(test)]
mod tests;

pub use hydra::HydraAuthenticator;
pub use simple_jwt::{Claims, SimpleJwtAuthenticator};

/// A refused request: the status and the `message` of the error body.
pub type AuthFailure = (StatusCode, String);

pub(crate) fn auth_failure(status: StatusCode, message: impl Into<String>) -> AuthFailure {
    (status, message.into())
}

/// The caller of an authenticated request (a request extension,
/// `Option<AuthUser>`: `None` in open mode).
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct AuthUser {
    /// Simple JWT: the `uid`. Hydra: the token's `sub` (else `client_id`).
    pub id: String,
    /// Simple JWT: the `credential`. Empty for a Hydra token.
    pub credential: String,
}

/// The two schemes and the header each one reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthScheme {
    SimpleJwt,
    Hydra,
}

impl AuthScheme {
    pub fn header(self) -> &'static str {
        match self {
            AuthScheme::SimpleJwt => simple_jwt::HEADER,
            AuthScheme::Hydra => "authorization",
        }
    }

    /// The `method` label of `haruki_sekai_auth_requests_total`.
    pub fn metric_label(self) -> &'static str {
        match self {
            AuthScheme::SimpleJwt => "simple_jwt",
            AuthScheme::Hydra => "hydra",
        }
    }
}

/// One way of checking a presented token for a server.
pub trait Authenticator: Send + Sync {
    fn scheme(&self) -> AuthScheme;

    /// Check `token` (the header value, without any `Bearer ` prefix) for
    /// `server` (the lower-case path segment after `/api` or `/image`).
    fn authenticate<'a>(
        &'a self,
        token: &'a str,
        server: &'a str,
    ) -> BoxFuture<'a, Result<AuthUser, AuthFailure>>;
}

/// The public API's authentication: the schemes that are on, or open mode.
/// The default refuses every request (`401 Missing token`): open mode is
/// only ever asked for ([`Auth::open`]).
pub struct Auth {
    simple_jwt: Option<Arc<SimpleJwtAuthenticator>>,
    hydra: Option<Arc<HydraAuthenticator>>,
    /// Open mode, asked for explicitly: no token is read.
    open: bool,
}

impl Default for Auth {
    /// No scheme and not open: every request is refused. A library user
    /// that fills `AppState::auth` with a default never runs open by
    /// accident.
    fn default() -> Self {
        Self::deny_all()
    }
}

impl Auth {
    /// Open mode: no scheme, every authenticated route is public.
    pub fn open() -> Self {
        Self {
            simple_jwt: None,
            hydra: None,
            open: true,
        }
    }

    /// No scheme and not open: every authenticated request is refused with
    /// `401 Missing token`.
    pub fn deny_all() -> Self {
        Self {
            simple_jwt: None,
            hydra: None,
            open: false,
        }
    }

    /// The given schemes. With neither this refuses every request (it is
    /// never open mode: use [`Auth::open`] for that).
    pub fn new(
        simple_jwt: Option<SimpleJwtAuthenticator>,
        hydra: Option<HydraAuthenticator>,
    ) -> Self {
        Self {
            simple_jwt: simple_jwt.map(Arc::new),
            hydra: hydra.map(Arc::new),
            open: false,
        }
    }

    /// The API's authentication from its resolved settings: simple JWT on
    /// the users database `db` (required when simple JWT is on, as
    /// `db::connect_dependencies` guarantees: `database.enabled`), Hydra
    /// with its keys loaded (`HydraAuthenticator::start`: disk cache, one
    /// bounded fetch, scheduled refreshes). Settings with both schemes off
    /// are open mode (the config asked for it; `main` logs the banner).
    pub async fn from_settings(
        settings: &crate::config::AuthSettings,
        db: Option<&sea_orm::DatabaseConnection>,
        redis: &crate::db::RedisSlot,
    ) -> anyhow::Result<Self> {
        if settings.is_open() {
            return Ok(Self::open());
        }
        let simple_jwt = match &settings.simple_jwt {
            Some(simple) => {
                let db = db.ok_or_else(|| {
                    anyhow::anyhow!("simple JWT is enabled but the users database is not connected")
                })?;
                Some(
                    SimpleJwtAuthenticator::new(
                        simple.signing_key.clone(),
                        db.clone(),
                        redis.clone(),
                    )
                    .with_leeway(simple.leeway),
                )
            }
            None => None,
        };
        let hydra = match &settings.hydra {
            Some(hydra) => {
                let hydra = HydraAuthenticator::new(hydra.clone())
                    .map_err(|e| anyhow::anyhow!("Hydra JWKS client: {e}"))?;
                hydra.start().await;
                Some(hydra)
            }
            None => None,
        };
        Ok(Self::new(simple_jwt, hydra))
    }

    /// Open mode: every authenticated route is public. False for an
    /// [`Auth`] that refuses everything (no scheme, not open).
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn hydra(&self) -> Option<&Arc<HydraAuthenticator>> {
        self.hydra.as_ref()
    }

    /// Authenticate a request to `path`. `Ok(None)` in open mode (no
    /// header is even read); with no scheme and not open, `401 Missing
    /// token` whatever is sent. Dispatch: `x-haruki-sekai-token` goes to simple
    /// JWT when it is on, else `Authorization` to Hydra when it is on; a
    /// header of a scheme that is off is ignored, so with no usable header
    /// the answer is 401 `Missing token`. A token a scheme refuses is never
    /// tried against the other.
    pub async fn authorize(
        &self,
        headers: &HeaderMap,
        path: &str,
    ) -> Result<Option<AuthUser>, AuthFailure> {
        if self.is_open() {
            return Ok(None);
        }
        let (method, result) = self.dispatch(headers, path).await;
        crate::telemetry::auth_request(
            method,
            result
                .as_ref()
                .err()
                .map(|(status, message)| (status.as_u16(), message.as_str())),
        );
        result.map(Some)
    }

    /// [`Self::authorize`] past open mode, with the method label of the
    /// verdict (`haruki_sekai_auth_requests_total`): the scheme whose header
    /// was used, or `none` when no usable header was sent.
    async fn dispatch(
        &self,
        headers: &HeaderMap,
        path: &str,
    ) -> (&'static str, Result<AuthUser, AuthFailure>) {
        let (authenticator, token): (&dyn Authenticator, Result<&str, AuthFailure>) = match (
            &self.simple_jwt,
            headers.get(simple_jwt::HEADER),
            &self.hydra,
            headers.get(AUTHORIZATION),
        ) {
            (Some(simple), Some(value), _, _) => (simple.as_ref(), header_text(value)),
            (_, _, Some(hydra), Some(value)) => (hydra.as_ref(), bearer_token(value)),
            _ => {
                return (
                    "none",
                    Err(auth_failure(StatusCode::UNAUTHORIZED, "Missing token")),
                )
            }
        };
        let method = authenticator.scheme().metric_label();
        let token = match token {
            Ok(token) => token,
            Err(failure) => return (method, Err(failure)),
        };
        tracing::debug!("Extracting server from path: {}", path);
        let server = extract_server_from_path(path);
        tracing::debug!("Extracted server: {}", server);
        (method, authenticator.authenticate(token, &server).await)
    }

    /// The `/health` `auth` field: present in open mode and when Hydra is
    /// on, absent otherwise (a simple-JWT-only node's `/health` is
    /// unchanged; so is a deny-all one's).
    pub fn health(&self) -> Option<AuthHealth> {
        if self.is_open() {
            return Some(AuthHealth {
                mode: "open",
                hydra: None,
            });
        }
        let hydra = self.hydra.as_ref()?.status();
        Some(AuthHealth {
            mode: "enforced",
            hydra: Some(HydraHealth {
                keys: hydra.keys,
                source: hydra.source.as_str(),
                last_refresh_at: hydra.last_refresh_at,
                last_failure_at: hydra.last_failure_at,
            }),
        })
    }
}

fn header_text(value: &axum::http::HeaderValue) -> Result<&str, AuthFailure> {
    value
        .to_str()
        .map_err(|_| auth_failure(StatusCode::UNAUTHORIZED, "Invalid token header"))
}

/// The token of an `Authorization: Bearer <token>` header (scheme name
/// case-insensitive).
fn bearer_token(value: &axum::http::HeaderValue) -> Result<&str, AuthFailure> {
    let text = header_text(value)?.trim();
    match text.split_once(' ') {
        Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => {
            let token = token.trim();
            if token.is_empty() {
                Err(auth_failure(StatusCode::UNAUTHORIZED, "Missing token"))
            } else {
                Ok(token)
            }
        }
        _ => Err(auth_failure(
            StatusCode::UNAUTHORIZED,
            "Unsupported authorization scheme",
        )),
    }
}

/// The server a request is for: the segment after `/api` or `/image`
/// (else the first one), lower-cased.
pub fn extract_server_from_path(path: &str) -> String {
    let mut parts = path.split('/').filter(|s| !s.is_empty());
    let first = match parts.next() {
        Some(part) => part,
        None => return String::new(),
    };
    let server = if first.eq_ignore_ascii_case("api") || first.eq_ignore_ascii_case("image") {
        parts.next().unwrap_or_default()
    } else {
        first
    };
    server.to_ascii_lowercase()
}

/// `/health` `auth`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AuthHealth {
    /// `open` (no scheme on: every route public) or `enforced`.
    pub mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hydra: Option<HydraHealth>,
}

/// The Hydra signing keys in use.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HydraHealth {
    pub keys: usize,
    /// `none`, `disk` (the cache, no fetch has worked since the start) or
    /// `remote`.
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_refresh_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_failure_at: Option<u64>,
}
