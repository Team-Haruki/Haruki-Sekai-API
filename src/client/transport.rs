//! `GameTransport`: the one place a request to a region's game API host is
//! built and sent.
//!
//! Every exchange with the game API host (API calls, raw master streams,
//! logins and standby/failback probes, the Nuverse login metadata, CP images
//! and blobs) goes out through [`GameTransport::send`]. It is where
//!
//! - the request headers are applied: the identity headers from the region's
//!   [`VersionState`] (only `X-App-Version` / `X-App-Hash` on a metadata
//!   read), the configured headers and JP cookie, the account's `device_id`,
//!   the session token and a fresh `X-Request-Id`;
//! - the rotated session token of the response is stored (every exchange but
//!   a Provider login, which reads its token itself);
//! - an HTTP answer on the active route is reported to the egress pool
//!   (`note_route_alive`) for game calls and images;
//! - every exchange sent is counted (`haruki_sekai_game_http_requests_total`;
//!   a request that could not be built never left and is not).
//!
//! Which route an exchange takes is the caller's decision (the active route,
//! or a standby / the primary for a probe): the verdicts that need logins
//! through other routes (`SekaiClient::login_locked`,
//! `SekaiClient::handle_route_failure`) stay with the client. So does the
//! account's api lock: callers hold it (an `ApiGuard`) around every exchange
//! that spends or rotates the session token.
//!
//! The transport is a borrowed view of the client's state, built per call
//! (`SekaiClient::transport`), so it always sees the client's current egress
//! pool and headers.

use std::collections::HashMap;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use reqwest::{Method, Response};
use tracing::debug;
use uuid::Uuid;

use crate::config::ServerRegion;
use crate::error::AppError;
use crate::telemetry;

use super::egress::{EgressPool, EgressRoute};
use super::session::AccountSession;
use super::version_state::{VersionState, APP_HASH_HEADER, APP_VERSION_HEADER};

/// What an exchange is. It decides the identity headers, whether the
/// response's session token is stored, whether an answer is reported to the
/// egress pool, and the `exchange` label of the request metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exchange {
    /// An authenticated game API call below `/api` (decoded or raw).
    Api,
    /// An authenticated image or blob on the API host outside `/api` (CP).
    Image,
    /// A login, on the active route or through a probed one.
    Login,
    /// A login that authenticates with its credential alone
    /// (`LoginStyle::Credential`, a Provider credential): it carries no
    /// session token, and the response's token is the client's to read, not
    /// stored here. Counted as `login`.
    CredentialLogin,
    /// The Nuverse login metadata (`/api/user/{id}/login`). It is sent
    /// without `X-Data-Version` / `X-Asset-Version`: the endpoint reports
    /// the current ones and must not be told the old ones.
    Metadata,
}

impl Exchange {
    /// The `exchange` label of `haruki_sekai_game_http_requests_total`.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Image => "image",
            Self::Login | Self::CredentialLogin => "login",
            Self::Metadata => "metadata",
        }
    }

    /// An HTTP answer to it shows the active route delivers (clears the
    /// call-failure streak). Login verdicts are the client's.
    fn reports_route(self) -> bool {
        matches!(self, Self::Api | Self::Image)
    }
}

/// One request to the game API host.
pub(crate) struct GameRequest<'a> {
    pub exchange: Exchange,
    pub method: Method,
    /// The URL from [`GameTransport::url`].
    pub url: String,
    /// The Provider credential's device id: replaces a configured
    /// `device_id` header.
    pub device_id: Option<&'a str>,
    /// The session token to send (read under the account's api lock).
    pub token: Option<&'a str>,
    pub query: Option<&'a HashMap<String, String>>,
    pub body: Option<Bytes>,
    /// The whole request, body included; `None` keeps the route client's.
    pub timeout: Option<Duration>,
    /// Until the response headers arrive; `None` sets no separate bound.
    pub header_timeout: Option<Duration>,
}

/// Why an exchange got no HTTP response.
#[derive(Debug)]
pub(crate) enum SendFailure {
    /// The request could not be built or sent, or the connection failed.
    Network(reqwest::Error),
    /// The response headers did not arrive within `header_timeout`.
    HeaderTimeout,
}

impl SendFailure {
    /// The error the client reports for it.
    pub(crate) fn into_app_error(self) -> AppError {
        match self {
            Self::Network(error) => AppError::NetworkError(error.to_string()),
            Self::HeaderTimeout => {
                AppError::NetworkError("timed out waiting for response headers".to_string())
            }
        }
    }
}

/// A borrowed view of one region client's request state; see the module
/// docs.
pub(crate) struct GameTransport<'a> {
    pub region: ServerRegion,
    /// `servers.<region>.api_url`.
    pub api_url: &'a str,
    /// The configured headers and the JP cookie (`SekaiClient::headers`).
    pub headers: &'a Mutex<HashMap<String, String>>,
    pub version_state: &'a VersionState,
    pub egress: &'a EgressPool,
}

impl<'a> GameTransport<'a> {
    /// The URL of `path` (starting with `/`) on the game API host.
    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{}", self.api_url, path)
    }

    /// The active route and the egress epoch it belongs to.
    pub(crate) fn active_route(&self) -> (u64, &'a EgressRoute) {
        self.egress.active_route()
    }

    /// Send `request` through `route` and return the response once its
    /// headers are in (the body is the caller's). `epoch` is the egress
    /// epoch when `route` is the active one, `None` for a probe through a
    /// standby or the primary. `session` is the account the request is sent
    /// for: its rotated token is stored here.
    pub(crate) async fn send(
        &self,
        route: &EgressRoute,
        epoch: Option<u64>,
        session: &AccountSession,
        request: GameRequest<'_>,
    ) -> Result<Response, SendFailure> {
        let exchange = request.exchange;
        let header_timeout = request.header_timeout;
        // A request that cannot be built (an invalid configured header) was
        // never sent: it is not counted.
        let built = self.build(route, request).map_err(SendFailure::Network)?;
        let outcome = match header_timeout {
            Some(limit) => match tokio::time::timeout(limit, route.client.execute(built)).await {
                Ok(result) => result.map_err(SendFailure::Network),
                Err(_) => Err(SendFailure::HeaderTimeout),
            },
            None => route
                .client
                .execute(built)
                .await
                .map_err(SendFailure::Network),
        };
        let result = match &outcome {
            Ok(response) => {
                if exchange.reports_route() {
                    if let Some(epoch) = epoch {
                        self.egress.note_route_alive(epoch);
                    }
                }
                if exchange != Exchange::CredentialLogin {
                    self.rotate_token(session, response);
                }
                telemetry::http_status_class(response.status().as_u16())
            }
            Err(SendFailure::Network(_)) => "network_error",
            Err(SendFailure::HeaderTimeout) => "header_timeout",
        };
        telemetry::game_http_request(self.region, &route.name, exchange.as_str(), result);
        outcome
    }

    /// The request with its headers, in the order they have always been
    /// sent: identity, configured, `device_id`, session token, request id.
    fn build(
        &self,
        route: &EgressRoute,
        request: GameRequest<'_>,
    ) -> Result<reqwest::Request, reqwest::Error> {
        let app_identity_only = request.exchange == Exchange::Metadata;
        let mut builder = route.client.request(request.method, &request.url);
        builder = self.version_state.with_headers(|identity| {
            identity
                .iter()
                .filter(|(name, _)| {
                    !app_identity_only || *name == APP_VERSION_HEADER || *name == APP_HASH_HEADER
                })
                .fold(builder, |builder, (name, value)| {
                    builder.header(name, value)
                })
        });
        {
            let headers = self.headers.lock();
            for (name, value) in headers.iter() {
                let skip = name.eq_ignore_ascii_case("x-request-id")
                    || (request.device_id.is_some() && name.eq_ignore_ascii_case("device_id"))
                    || (app_identity_only
                        && (name.eq_ignore_ascii_case("x-data-version")
                            || name.eq_ignore_ascii_case("x-asset-version")));
                if !skip {
                    builder = builder.header(name, value);
                }
            }
        }
        if let Some(device_id) = request.device_id {
            builder = builder.header("device_id", device_id);
        }
        if let Some(token) = request.token {
            builder = builder.header("X-Session-Token", token);
        }
        builder = builder.header("X-Request-Id", Uuid::new_v4().to_string());
        if let Some(timeout) = request.timeout {
            builder = builder.timeout(timeout);
        }
        if let Some(query) = request.query {
            builder = builder.query(query);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let mut built = builder.build()?;
        if request.exchange == Exchange::CredentialLogin {
            // It authenticates with its credential alone.
            built.headers_mut().remove("x-session-token");
        }
        Ok(built)
    }

    /// Store the session token the game rotated into `response`.
    pub(crate) fn rotate_token(&self, session: &AccountSession, response: &Response) {
        if let Some(token) = response.headers().get("x-session-token") {
            if let Ok(token) = token.to_str() {
                let had_previous = session.get_session_token().is_some();
                session.set_session_token(Some(token.to_string()));
                // Log only rotation metadata — never token contents.
                debug!(
                    "{} Account #{} session token updated (had_previous: {})",
                    self.region.as_str().to_uppercase(),
                    session.user_id(),
                    had_previous
                );
            }
        }
    }
}
