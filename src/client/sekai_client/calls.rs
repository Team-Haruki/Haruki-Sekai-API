//! One game call: under the account's api lock, through the request funnel
//! (`client::transport::GameTransport`) on the active egress route, and the
//! classification and decoding of its answer.

use std::collections::HashMap;
use std::time::Duration;

use bytes::Bytes;
use indexmap::IndexMap;
use reqwest::Response;
use serde::de::DeserializeOwned;
use serde_json::Value as JsonValue;
use tracing::{error, info, warn};

use crate::client::credentials::FirstUse;
use crate::client::session::{AccountSession, ApiGuard};
use crate::client::transport::{Exchange, GameRequest, SendFailure};
use crate::error::AppError;
use crate::telemetry::{self, AccountLock, LockPurpose};

use super::login::LoginCause;
use super::recovery::{self, Attempt};
use super::SekaiClient;

impl SekaiClient {
    /// Log a session in before use when it has no usable token (kept through
    /// a failed reload, or invalidated by an egress switch).
    pub(super) async fn ensure_logged_in(&self, session: &AccountSession) -> Result<(), AppError> {
        if !session.needs_login_on(self.egress.epoch()) {
            return Ok(());
        }
        let purpose = LockPurpose::FirstUse;
        let login_guard = telemetry::timed_lock(
            self.region,
            AccountLock::Login,
            purpose,
            session.lock_login(),
        )
        .await;
        let api = telemetry::timed_lock(
            self.region,
            AccountLock::Api,
            purpose,
            login_guard.lock_api(),
        )
        .await;
        let epoch = self.egress.epoch();
        if !session.needs_login_on(epoch) {
            return Ok(());
        }
        telemetry::relogin(self.region, session.pending_login_trigger(epoch));
        self.login_locked(&api, LoginCause::Relogin)
            .await
            .map(|_| ())
            .map_err(|e| {
                error!(
                    "{} Login before first use failed: {}",
                    self.region.as_str().to_uppercase(),
                    e
                );
                recovery::relogin_failure(e, AppError::SessionError)
            })
    }

    pub async fn call_api<T: serde::Serialize>(
        &self,
        session: &AccountSession,
        method: reqwest::Method,
        path: &str,
        data: Option<&T>,
        params: Option<&HashMap<String, String>>,
    ) -> Result<Response, AppError> {
        self.call_api_with_timeout(session, method, path, data, params, None)
            .await
    }

    pub(super) async fn call_api_with_timeout<T: serde::Serialize>(
        &self,
        session: &AccountSession,
        method: reqwest::Method,
        path: &str,
        data: Option<&T>,
        params: Option<&HashMap<String, String>>,
        request_timeout: Option<Duration>,
    ) -> Result<Response, AppError> {
        let timeouts = SendTimeouts {
            total: request_timeout,
            headers: None,
        };
        self.send_api(session, method, Target::Api(path), data, params, timeouts)
            .await
            .map(|(response, _sent)| response)
    }

    /// Send one game API call (or, with [`Target::Image`], an image GET on
    /// the API host) and report what it was sent with (token and data
    /// version, read under the account's api lock, so they are exactly what
    /// went out even when the call queued behind others). The api lock is
    /// held until the response headers are in, so the token the response
    /// rotates is stored before the next call on the account reads it.
    pub(super) async fn send_api<T: serde::Serialize>(
        &self,
        session: &AccountSession,
        method: reqwest::Method,
        target: Target<'_>,
        data: Option<&T>,
        params: Option<&HashMap<String, String>>,
        timeouts: SendTimeouts,
    ) -> Result<(Response, Sent), AppError> {
        let purpose = match target {
            Target::Api(_) => LockPurpose::Call,
            Target::Image(_) => LockPurpose::Image,
        };
        let api_guard = if self.credentials.first_use() == FirstUse::UnderApiLock {
            let guard = self.lock_api_timed(session, purpose).await;
            if !session.is_usable(chrono::Utc::now().timestamp()) {
                return Err(AppError::NoAccountError);
            }
            let epoch = self.egress.epoch();
            if session.needs_login_on(epoch) {
                telemetry::relogin(self.region, session.pending_login_trigger(epoch));
                match self.login_locked(&guard, LoginCause::Relogin).await {
                    Ok(_) => {}
                    Err(AppError::UpgradeRequired) if !self.egress.is_gated() => {
                        self.refresh_version().await?;
                        let login = self.login_locked(&guard, LoginCause::Relogin).await?;
                        self.adopt_login_versions_locked(&guard, login).await;
                    }
                    Err(error) => return Err(error),
                }
            }
            guard
        } else {
            self.ensure_logged_in(session).await?;
            self.lock_api_timed(session, purpose).await
        };
        let transport = self.transport();
        let (epoch, route) = transport.active_route();
        let sent = self.sent(session);
        let device_id = self
            .credentials
            .decorate_call(session, epoch, sent.token.as_deref())?;
        let user_id = session.user_id();
        let (exchange, url, path) = match target {
            Target::Api(path) => (
                Exchange::Api,
                transport
                    .url(&format!("/api{path}"))
                    .replace("{userId}", &user_id),
                path,
            ),
            Target::Image(path) => (Exchange::Image, transport.url(&format!("/{path}")), path),
        };
        info!("Account #{} {} {}", user_id, method, path);
        // Only idempotent requests are retried at the network layer: a timed-out
        // POST/PUT may already have been executed server-side, so resending it
        // risks double-executing the game action. An image is tried once: it
        // holds the account's api lock, and a retry would double how long a
        // stalled one holds up the game calls queued behind it.
        let max_attempts = if method == reqwest::Method::GET && exchange == Exchange::Api {
            2
        } else {
            1
        };
        let packed = match data {
            Some(body_data) => Some(Bytes::from(self.cryptor().pack(body_data)?)),
            None => None,
        };
        let mut last_error = None;
        for attempt in 1..=max_attempts {
            let request = GameRequest {
                exchange,
                method: method.clone(),
                url: url.clone(),
                device_id: device_id.as_deref(),
                token: sent.token.as_deref(),
                query: params,
                body: packed.clone(),
                timeout: timeouts.total,
                header_timeout: timeouts.headers,
            };
            match transport.send(route, Some(epoch), session, request).await {
                Ok(resp) => return Ok((resp, sent)),
                Err(SendFailure::Network(e)) => {
                    self.log_request_error(&e, &user_id, attempt, max_attempts);
                    last_error = Some(SendFailure::Network(e).into_app_error());
                }
                Err(SendFailure::HeaderTimeout) => {
                    warn!(
                        "{} Account #{} got no response headers in time (attempt {}/{})",
                        self.region.as_str().to_uppercase(),
                        user_id,
                        attempt,
                        max_attempts
                    );
                    last_error = Some(SendFailure::HeaderTimeout.into_app_error());
                }
            }
            if attempt < max_attempts {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        let error = last_error.unwrap_or(AppError::NetworkError(
            "Request failed after retries".to_string(),
        ));
        drop(api_guard);
        self.handle_route_failure(session, epoch, &error).await;
        Err(error)
    }

    /// Take the account's api lock for `purpose`, recording the wait and
    /// the queue in front of it.
    pub(super) async fn lock_api_timed<'a>(
        &self,
        session: &'a AccountSession,
        purpose: LockPurpose,
    ) -> ApiGuard<'a> {
        telemetry::timed_lock(self.region, AccountLock::Api, purpose, session.lock_api()).await
    }

    pub(super) fn log_request_error(
        &self,
        error_value: &reqwest::Error,
        user_id: &str,
        attempt: usize,
        max_attempts: usize,
    ) {
        let region = self.region.as_str().to_uppercase();
        if error_value.is_timeout() {
            warn!(
                "{} Account #{} request timed out (attempt {}/{})",
                region, user_id, attempt, max_attempts
            );
        } else {
            error!(
                "{} Request error (attempt {}/{}): {}",
                region, attempt, max_attempts, error_value
            );
        }
    }

    pub async fn get(
        &self,
        session: &AccountSession,
        path: &str,
        params: Option<&HashMap<String, String>>,
    ) -> Result<Response, AppError> {
        self.call_api::<()>(session, reqwest::Method::GET, path, None, params)
            .await
    }

    pub async fn get_with_timeout(
        &self,
        session: &AccountSession,
        path: &str,
        params: Option<&HashMap<String, String>>,
        timeout: Duration,
    ) -> Result<Response, AppError> {
        self.call_api_with_timeout::<()>(
            session,
            reqwest::Method::GET,
            path,
            None,
            params,
            Some(timeout),
        )
        .await
    }

    pub async fn post<T: serde::Serialize>(
        &self,
        session: &AccountSession,
        path: &str,
        data: Option<&T>,
        params: Option<&HashMap<String, String>>,
    ) -> Result<Response, AppError> {
        self.call_api(session, reqwest::Method::POST, path, data, params)
            .await
    }

    /// Read a game response whole, classify its status
    /// (`recovery::classify_status`), then decode the encrypted body with
    /// `decode`. Shared by the typed, ordered, and value response handlers;
    /// a recoverable rejection is returned as its error.
    pub(super) async fn handle_octet_response<R>(
        &self,
        resp: Response,
        decode: impl FnOnce(&[u8]) -> Result<R, AppError>,
    ) -> Result<(R, u16), AppError> {
        match self.read_game_response(resp, decode).await? {
            Attempt::Done(decoded) => Ok(decoded),
            Attempt::Recover(error) => Err(error),
        }
    }

    pub async fn handle_response<T: DeserializeOwned>(
        &self,
        resp: Response,
    ) -> Result<T, AppError> {
        self.handle_octet_response(resp, |body| Ok(self.cryptor().unpack::<T>(body)?))
            .await
            .map(|(value, _status)| value)
    }

    pub async fn handle_response_ordered(
        &self,
        resp: Response,
    ) -> Result<(IndexMap<String, serde_json::Value>, u16), AppError> {
        self.handle_octet_response(resp, |body| Ok(self.cryptor().unpack_ordered(body)?))
            .await
    }

    /// Like `handle_response_ordered` but yields a `serde_json::Value` directly,
    /// avoiding the `IndexMap -> Value` rebuild on the hot game-API path.
    pub async fn handle_response_value(
        &self,
        resp: Response,
    ) -> Result<(JsonValue, u16), AppError> {
        self.handle_octet_response(resp, |body| Ok(self.cryptor().unpack_value(body)?))
            .await
    }
}

/// What `send_api` sends: where on the game API host, and so which
/// [`Exchange`] it is.
#[derive(Clone, Copy)]
pub(super) enum Target<'a> {
    /// A game API path below `/api`; `{userId}` becomes the account's id.
    Api(&'a str),
    /// A path on the API host outside `/api`, without its leading `/` (CP
    /// images and blobs).
    Image(&'a str),
}

/// Client-side bounds of one game API call; unset ones fall back to the
/// HTTP client's own.
#[derive(Clone, Copy, Default)]
pub(super) struct SendTimeouts {
    /// The whole request, body included.
    pub(super) total: Option<Duration>,
    /// Until the response headers arrive, per attempt.
    pub(super) headers: Option<Duration>,
}

/// What a call was about to be sent with. A recovery compares it with the
/// current state to tell whether another request already did the work.
pub(super) struct Sent {
    pub(super) token: Option<String>,
    pub(super) data_version: Option<String>,
}
