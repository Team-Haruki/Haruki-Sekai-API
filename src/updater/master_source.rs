//! Where the master producer's version check and its payloads come from.
//!
//! A version check ([`VersionSource::check`]) logs in and reports the
//! version metadata; the [`PayloadSource`] it hands back fetches that
//! version's CP master splits with the same accounts. This node's own
//! accounts are [`LocalAccounts`]; a peer lending its accounts is
//! [`RemoteMasterSource`] (login probe + relayed split bytes). Everything
//! else the producer needs about the region (settings, cipher, schema, the
//! CDN client, the version state) comes from its `RegionContext`, so a
//! remote-account producer needs no game client for the region.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use tracing::{error, warn};

use super::master::{
    AppIdentity, CP_MASTER_SPLIT_MAX_RETRIES, CP_MASTER_SPLIT_RETRY_DELAY_SECS,
    MASTER_HEADER_TIMEOUT_SECS, MASTER_STALL_TIMEOUT_SECS, MASTER_TOTAL_TIMEOUT_SECS,
};
use crate::client::helper::stream_response_to_file;
use crate::client::{AccountSession, LoginResponse, RawTimeouts, SekaiClient};
use crate::config::{MasterRemoteSourceConfig, ServerRegion};
use crate::error::AppError;
use crate::upstream::GameStreamRequest;

/// The producer's version check.
pub trait VersionSource: Send + Sync {
    /// Log in and report the version metadata, with the source of this
    /// version's payloads. On failure the source has logged why, except
    /// for `AppError::UnderMaintenance` (the game is down for maintenance),
    /// which the producer reports once per maintenance, not every check.
    fn check(&self) -> BoxFuture<'_, Result<VersionCheck<'_>, AppError>>;
}

/// What one version check found.
pub struct VersionCheck<'a> {
    /// The version metadata the login reported.
    pub login: LoginResponse,
    /// The app identity the account node logged in with (a remote check
    /// only): adopted forward-only with the new version.
    pub remote_app: Option<AppIdentity>,
    /// This version's CP master splits, fetched with the accounts the check
    /// used.
    pub payloads: Box<dyn PayloadSource + 'a>,
}

/// Where a version's CP master splits come from. A Nuverse master is a CDN
/// blob the producer downloads itself.
pub trait PayloadSource: Send + Sync {
    /// Stream the split at `api_path` (still encrypted) into `dest`; returns
    /// the byte count. Retries are the source's own.
    fn fetch_split<'a>(
        &'a self,
        api_path: &'a str,
        dest: &'a Path,
    ) -> BoxFuture<'a, Result<u64, AppError>>;
}

impl<T: PayloadSource + ?Sized> PayloadSource for &T {
    fn fetch_split<'a>(
        &'a self,
        api_path: &'a str,
        dest: &'a Path,
    ) -> BoxFuture<'a, Result<u64, AppError>> {
        (**self).fetch_split(api_path, dest)
    }
}

/// This node's own accounts: the version check is the client's
/// `probe_login` on one session, and the splits are downloaded with that
/// session.
pub struct LocalAccounts {
    client: Arc<SekaiClient>,
}

impl LocalAccounts {
    pub fn new(client: Arc<SekaiClient>) -> Self {
        Self { client }
    }
}

impl VersionSource for LocalAccounts {
    fn check(&self) -> BoxFuture<'_, Result<VersionCheck<'_>, AppError>> {
        Box::pin(async move {
            let region = self.client.region().as_str().to_uppercase();
            let Some(session) = self.client.get_session() else {
                error!("{} No session available", region);
                return Err(AppError::NoAccountError);
            };
            // The version check (`SekaiClient::probe_login`): its failures
            // never judge the serving egress route, and a 426 re-reads the
            // version file and logs in once more inside the client.
            match self.client.probe_login(&session).await {
                Ok(login) => Ok(VersionCheck {
                    login,
                    remote_app: None,
                    payloads: Box::new(SessionSplits::new(&self.client, session)),
                }),
                Err(AppError::UnderMaintenance) => Err(AppError::UnderMaintenance),
                Err(e) => {
                    error!("{} Version-check login failed: {}", region, e);
                    Err(e)
                }
            }
        })
    }
}

/// CP master splits downloaded with one of this node's sessions (the one
/// the version check just logged in with).
pub struct SessionSplits<'a> {
    client: &'a SekaiClient,
    session: Arc<AccountSession>,
}

impl<'a> SessionSplits<'a> {
    pub fn new(client: &'a SekaiClient, session: Arc<AccountSession>) -> Self {
        Self { client, session }
    }

    /// Session/version recovery (403 relogin, 426 version refresh) is
    /// handled inside the raw GET; only transport errors are retried here.
    async fn download(&self, api_path: &str, dest: &Path) -> Result<u64, AppError> {
        let region = self.client.region().as_str().to_uppercase();
        for attempt in 1..=CP_MASTER_SPLIT_MAX_RETRIES {
            let result = async {
                let resp = self
                    .client
                    .get_game_api_raw_with_session(
                        &self.session,
                        api_path,
                        RawTimeouts {
                            headers: Duration::from_secs(MASTER_HEADER_TIMEOUT_SECS),
                            total: Duration::from_secs(MASTER_TOTAL_TIMEOUT_SECS),
                        },
                    )
                    .await?;
                // The raw GET passes 400/404/409 octet bodies through for
                // callers that decode game errors; a master split is only
                // ever a 200.
                let status = resp.status().as_u16();
                if status != 200 {
                    return Err(AppError::Unknown {
                        status,
                        body: format!("master split {} returned status {}", api_path, status),
                    });
                }
                stream_response_to_file(
                    resp,
                    dest,
                    Some(Duration::from_secs(MASTER_STALL_TIMEOUT_SECS)),
                )
                .await
            }
            .await;
            match result {
                Ok(len) => return Ok(len),
                Err(e)
                    if matches!(e, AppError::NetworkError(_))
                        && attempt < CP_MASTER_SPLIT_MAX_RETRIES =>
                {
                    warn!(
                        "{} Failed to download master split {} (attempt {}/{}): {}; retrying in {}s",
                        region,
                        api_path,
                        attempt,
                        CP_MASTER_SPLIT_MAX_RETRIES,
                        e,
                        CP_MASTER_SPLIT_RETRY_DELAY_SECS
                    );
                    tokio::time::sleep(Duration::from_secs(CP_MASTER_SPLIT_RETRY_DELAY_SECS)).await;
                }
                Err(e) => {
                    warn!(
                        "{} Failed to download master split {}: {}",
                        region, api_path, e
                    );
                    return Err(e);
                }
            }
        }
        Err(AppError::NetworkError(format!(
            "Failed to download master split {} after {} retries",
            api_path, CP_MASTER_SPLIT_MAX_RETRIES
        )))
    }
}

impl PayloadSource for SessionSplits<'_> {
    fn fetch_split<'a>(
        &'a self,
        api_path: &'a str,
        dest: &'a Path,
    ) -> BoxFuture<'a, Result<u64, AppError>> {
        Box::pin(self.download(api_path, dest))
    }
}

/// What a remote login probe yields: the version metadata as a LoginResponse
/// plus the account node's app identity.
pub struct RemoteProbe {
    pub login: LoginResponse,
    pub app: AppIdentity,
}

/// A peer node lending its game accounts to this node's master production.
/// The peer only ever executes a login (returning version metadata) or relays
/// an authenticated GET as an untouched encrypted byte stream; every
/// memory-heavy step (decrypt, decode, unpack, ingest) runs on this node.
pub struct RemoteMasterSource {
    region: ServerRegion,
    client: sekai_internal::InternalClient,
}

impl RemoteMasterSource {
    pub fn new(
        region: ServerRegion,
        config: &MasterRemoteSourceConfig,
        http: reqwest::Client,
    ) -> Self {
        Self {
            region,
            client: sekai_internal::InternalClient::new(http, &config.url, &config.token),
        }
    }

    /// Login on the account node; returns the version metadata as a
    /// LoginResponse (session token intentionally absent) plus the app
    /// identity that login used.
    pub(super) async fn probe(&self) -> Result<RemoteProbe, AppError> {
        use sekai_internal::CallError;
        let probe = self
            .client
            .login_probe(self.region.as_str())
            .await
            .map_err(|e| match e {
                CallError::Send(e) | CallError::Body(e) => {
                    AppError::NetworkError(format!("login probe: {}", e))
                }
                CallError::Status { status, .. } => {
                    AppError::NetworkError(format!("login probe returned {}", status))
                }
                CallError::Decode(e) => AppError::NetworkError(format!("login probe: {}", e)),
                CallError::Remote(remote) => remote.into(),
            })?;
        Ok(RemoteProbe {
            login: LoginResponse {
                session_token: String::new(),
                data_version: probe.data_version,
                asset_version: probe.asset_version,
                asset_hash: probe.asset_hash,
                suite_master_split_path: probe.suite_master_split_path,
                cdn_version: probe.cdn_version,
                user_registration: None,
            },
            app: AppIdentity {
                app_version: probe.app_version,
                app_hash: probe.app_hash,
            },
        })
    }

    /// Fetch one CP master split as the raw encrypted bytes relayed by the
    /// account node, streamed straight into `dest`. Neither node buffers the
    /// split: the relay forwards chunks and this side writes them to disk for
    /// the table-at-a-time decode. Returns the byte count.
    pub(super) async fn fetch_split_to_file(
        &self,
        api_path: &str,
        dest: &Path,
    ) -> Result<u64, AppError> {
        use sekai_internal::CallError;
        let stream = self
            .client
            .game_stream(&GameStreamRequest {
                server: self.region.as_str().to_string(),
                path: api_path.to_string(),
            })
            .await
            .map_err(|e| match e {
                CallError::Send(e) | CallError::Body(e) => {
                    AppError::NetworkError(format!("game stream: {}", e))
                }
                CallError::Status { status, .. } => {
                    AppError::NetworkError(format!("game stream returned {}", status))
                }
                CallError::Decode(e) => {
                    AppError::NetworkError(format!("game stream envelope: {}", e))
                }
                CallError::Remote(remote) => remote.into(),
            })?;
        // The relay forwards the game status out of band; anything but 200 is
        // not a master split and must not be decoded as one.
        let game_status = stream.game_status;
        if game_status != 200 {
            return Err(AppError::Unknown {
                status: game_status,
                body: format!(
                    "master split {} returned game status {}",
                    api_path, game_status
                ),
            });
        }
        // The bulk client's read timeout already catches a stalled relay.
        stream_response_to_file(stream.response, dest, None).await
    }
}

impl VersionSource for RemoteMasterSource {
    fn check(&self) -> BoxFuture<'_, Result<VersionCheck<'_>, AppError>> {
        Box::pin(async move {
            match self.probe().await {
                Ok(probe) => Ok(VersionCheck {
                    login: probe.login,
                    remote_app: Some(probe.app),
                    payloads: Box::new(self),
                }),
                // The account node's game login found the game under
                // maintenance (`kind: under_maintenance`).
                Err(AppError::UnderMaintenance) => Err(AppError::UnderMaintenance),
                Err(e) => {
                    error!(
                        "{} Remote login probe failed: {}",
                        self.region.as_str().to_uppercase(),
                        e
                    );
                    Err(e)
                }
            }
        })
    }
}

impl PayloadSource for RemoteMasterSource {
    fn fetch_split<'a>(
        &'a self,
        api_path: &'a str,
        dest: &'a Path,
    ) -> BoxFuture<'a, Result<u64, AppError>> {
        Box::pin(async move {
            let mut last_err =
                AppError::NetworkError("remote master split download failed".to_string());
            for attempt in 1..=CP_MASTER_SPLIT_MAX_RETRIES {
                match self.fetch_split_to_file(api_path, dest).await {
                    Ok(len) => return Ok(len),
                    Err(e) => last_err = e,
                }
                if attempt < CP_MASTER_SPLIT_MAX_RETRIES {
                    warn!(
                        "{} Remote master split {} attempt {}/{} failed: {}; retrying...",
                        self.region.as_str().to_uppercase(),
                        api_path,
                        attempt,
                        CP_MASTER_SPLIT_MAX_RETRIES,
                        last_err
                    );
                    tokio::time::sleep(Duration::from_secs(CP_MASTER_SPLIT_RETRY_DELAY_SECS)).await;
                }
            }
            Err(last_err)
        })
    }
}
