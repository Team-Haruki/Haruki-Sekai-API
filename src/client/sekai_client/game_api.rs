//! The game API entry points: decoded GET/POST calls and the raw GET relayed
//! as bytes, all through the recovery driver.

use std::collections::HashMap;

use reqwest::Response;
use serde_json::Value as JsonValue;

use crate::client::session::AccountSession;
use crate::error::AppError;
use crate::telemetry;

use super::recovery::{Decoded, Raw, RecoveryDriver};
use super::{RawTimeouts, SekaiClient};

impl SekaiClient {
    /// A decoded game GET. Its span carries the region and the endpoint
    /// kind (`telemetry::endpoint_kind`), never the path: game paths hold
    /// player ids. A call made for an HTTP request also logs that request's
    /// route template (`api::routes`).
    #[tracing::instrument(
        skip(self, path, params),
        fields(region = ?self.region, endpoint = telemetry::endpoint_kind(path))
    )]
    pub async fn get_game_api(
        &self,
        path: &str,
        params: Option<&HashMap<String, String>>,
    ) -> Result<(JsonValue, u16), AppError> {
        let started = std::time::Instant::now();
        let result = match self.get_session() {
            Some(session) => {
                self.drive_game_api::<()>(&session, reqwest::Method::GET, path, None, params, true)
                    .await
            }
            None => Err(AppError::NoClientAvailable),
        };
        telemetry::game_api_call(self.region, path, started, &result);
        result
    }

    /// Decoded game-API calls through the recovery driver
    /// (`recovery::RecoveryDriver`). `restore` enables the protocol's
    /// response restoration ([`Protocol::restore_api`]: Nuverse array->dict
    /// through the schema bundle; GET path only); POST callers pass `false`.
    pub(super) async fn drive_game_api<T: serde::Serialize>(
        &self,
        session: &AccountSession,
        method: reqwest::Method,
        path: &str,
        body: Option<&T>,
        params: Option<&HashMap<String, String>>,
        restore: bool,
    ) -> Result<(JsonValue, u16), AppError> {
        let ((mut json_value, upstream_status), sent) = RecoveryDriver::new(self, session, Decoded)
            .run(method, path, body, params)
            .await?;
        if restore && self.protocol().uses_schema_bundle() {
            // The body is in the data version the answered request was sent
            // with, whatever the region sends by now.
            let schema = self.ctx.schema_for_api(sent.data_version.as_deref()).await;
            json_value = self
                .protocol()
                .restore_api(schema.as_deref(), path, json_value)?;
        }
        Ok((json_value, upstream_status))
    }

    /// A decoded game POST; its span is the one of [`Self::get_game_api`].
    #[tracing::instrument(
        skip(self, path, body, params),
        fields(region = ?self.region, endpoint = telemetry::endpoint_kind(path))
    )]
    pub async fn post_game_api_body<T: serde::Serialize>(
        &self,
        path: &str,
        body: &T,
        params: Option<&HashMap<String, String>>,
    ) -> Result<(JsonValue, u16), AppError> {
        let started = std::time::Instant::now();
        let result = match self.get_session() {
            Some(session) => {
                self.drive_game_api(
                    &session,
                    reqwest::Method::POST,
                    path,
                    Some(body),
                    params,
                    false,
                )
                .await
            }
            None => Err(AppError::NoClientAvailable),
        };
        telemetry::game_api_call(self.region, path, started, &result);
        result
    }

    /// Authenticated game GET that returns the raw [`Response`] with its
    /// encrypted body untouched, for relaying to a peer node as a byte stream.
    /// Same status classification and recovery as `get_game_api` (relogin on
    /// 403, cookie refresh on XML-403, version refresh + relogin on 426, the
    /// same futility and gate rules; `recovery::RecoveryDriver`); only the
    /// body is never read on the success path. Game-level statuses that the
    /// decode path accepts (200/400/404/409 octet-stream) are returned as-is.
    pub async fn get_game_api_raw(
        &self,
        path: &str,
        timeouts: RawTimeouts,
    ) -> Result<Response, AppError> {
        let session = self.get_session().ok_or(AppError::NoClientAvailable)?;
        self.get_game_api_raw_with_session(&session, path, timeouts)
            .await
    }

    /// `get_game_api_raw` on a caller-chosen session (the master updater
    /// reuses the account it just logged in with).
    pub async fn get_game_api_raw_with_session(
        &self,
        session: &AccountSession,
        path: &str,
        timeouts: RawTimeouts,
    ) -> Result<Response, AppError> {
        let started = std::time::Instant::now();
        let result = self.drive_raw_game_api(session, path, timeouts).await;
        telemetry::game_api_call(self.region, path, started, &result);
        result
    }

    pub(super) async fn drive_raw_game_api(
        &self,
        session: &AccountSession,
        path: &str,
        timeouts: RawTimeouts,
    ) -> Result<Response, AppError> {
        RecoveryDriver::new(self, session, Raw(timeouts))
            .run::<()>(reqwest::Method::GET, path, None, None)
            .await
            .map(|(response, _sent)| response)
    }
}
