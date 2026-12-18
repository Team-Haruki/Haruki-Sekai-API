use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use super::git::GitHelper;
use super::master_stream::{walk_master_payload, MasterTableWriter};
use crate::client::helper::{
    cmp_version, compare_version, effective_app_version, stream_response_to_file, VersionInfo,
};
use crate::client::{AccountSession, LoginResponse, SekaiClient};
use crate::config::{AssetUpdaterInfo, GitConfig, MasterRemoteSourceConfig, ServerRegion};
use crate::error::AppError;
use crate::upstream::{
    GameStreamRequest, InternalApiResponse, LoginProbeRequest, LoginProbeResponse,
};

const ASSET_UPDATER_CONFLICT_RETRY_DELAY_SECS: u64 = 60;
const ASSET_UPDATER_MAX_CONFLICT_RETRIES: u8 = 10;
const CP_MASTER_SPLIT_MAX_RETRIES: u8 = 3;
const CP_MASTER_SPLIT_RETRY_DELAY_SECS: u64 = 2;
/// One payload is decoded at a time across all regions. Every region's check
/// fires on the same cron second, and a Nuverse compact table costs over a
/// hundred megabytes while it is decoded, so concurrent decodes would stack
/// their peaks on a node with little memory to spare. A decode takes seconds.
static DECODE_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// Bounds of one master payload download. A split can be tens of megabytes
/// and the route to the game slow, so the body is bounded by lack of progress
/// rather than by a total time: a total of 120 s used to fail a 58 MB split
/// at 120 s again and again, each attempt starting over.
pub(crate) const MASTER_HEADER_TIMEOUT_SECS: u64 = 120;
pub(crate) const MASTER_STALL_TIMEOUT_SECS: u64 = 60;
pub(crate) const MASTER_TOTAL_TIMEOUT_SECS: u64 = 30 * 60;

/// Wait after the first failed production of a version; it doubles with
/// every further failure of the same version up to
/// [`VERSION_FAILURE_BACKOFF_MAX`]. The version check itself still runs on
/// every tick: only the download/decode/save of that version (and the asset
/// updater calls it triggers) is held back.
const VERSION_FAILURE_BACKOFF_MIN: Duration = Duration::from_secs(60);
const VERSION_FAILURE_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
/// Cron ticks drift by a little; a retry due within this much of a tick
/// runs on that tick rather than the next one.
const VERSION_FAILURE_BACKOFF_SLACK: Duration = Duration::from_secs(5);

/// The version a login reported, as far as production goes: a failure is
/// remembered against this, and any change starts afresh.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VersionKey {
    data_version: String,
    asset_version: String,
    asset_hash: String,
    cdn_version: i32,
}

impl VersionKey {
    fn of(login: &LoginResponse) -> Self {
        Self {
            data_version: login.data_version.clone(),
            asset_version: login.asset_version.clone(),
            asset_hash: login.asset_hash.clone(),
            cdn_version: login.cdn_version,
        }
    }
}

/// Per-version failure backoff of one region's producer. Without it a
/// version whose production keeps failing (a payload that does not decode, a
/// CDN blob that is not there yet) is downloaded and decoded every minute
/// (about 358 MB for CN), holding the process-wide decode permit and calling
/// the asset updaters again each time.
#[derive(Debug, Default)]
struct VersionBackoff {
    state: Option<VersionFailures>,
}

#[derive(Debug)]
struct VersionFailures {
    key: VersionKey,
    failures: u32,
    retry_at: std::time::Instant,
}

impl VersionBackoff {
    /// `Some((failures, wait))` while production of `key` is held back.
    /// Another version forgets the failures of the previous one.
    fn holds(&mut self, key: &VersionKey, now: std::time::Instant) -> Option<(u32, Duration)> {
        let state = self.state.as_ref()?;
        if &state.key != key {
            self.state = None;
            return None;
        }
        let due = state.retry_at.checked_sub(VERSION_FAILURE_BACKOFF_SLACK)?;
        (now < due).then(|| (state.failures, state.retry_at - now))
    }

    /// Production of `key`, started at `started`, failed. Returns the wait
    /// before the next attempt.
    fn failed(&mut self, key: &VersionKey, started: std::time::Instant) -> Duration {
        let failures = match &self.state {
            Some(state) if &state.key == key => state.failures.saturating_add(1),
            _ => 1,
        };
        let wait = VERSION_FAILURE_BACKOFF_MIN
            .saturating_mul(1u32 << (failures - 1).min(16))
            .min(VERSION_FAILURE_BACKOFF_MAX);
        self.state = Some(VersionFailures {
            key: key.clone(),
            failures,
            retry_at: started + wait,
        });
        wait
    }

    fn succeeded(&mut self) {
        self.state = None;
    }

    #[cfg(test)]
    fn expire(&mut self) {
        if let Some(state) = &mut self.state {
            state.retry_at = std::time::Instant::now();
        }
    }
}

/// The asset updater answers 409 both for "a job is already running" (worth
/// retrying) and for "region `xx` is disabled" on a node that does not own the
/// region (never going to succeed). Only the latter is matched here.
fn is_region_disabled_conflict(body: &str) -> bool {
    body.to_ascii_lowercase().contains("is disabled")
}

#[derive(Debug, Serialize, Deserialize)]
struct AssetUpdaterPayload {
    region: String,
    asset_version: String,
    asset_hash: String,
    dry_run: bool,
    /// The appVersion this check logged in with. An updater 7.3.0+ adopts it
    /// for a Nuverse region when it is newer and its CDN answers it, so the
    /// first job after an app update already uses the new version; older
    /// updaters ignore the field.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    app_version: String,
}

/// The appVersion/appHash a login actually used, as reported by the account
/// node. Empty fields mean "unknown, keep what is on disk".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppIdentity {
    pub app_version: String,
    pub app_hash: String,
}

impl AppIdentity {
    pub fn is_known(&self) -> bool {
        !self.app_version.trim().is_empty() || !self.app_hash.trim().is_empty()
    }
}

/// Overwrite the appVersion/appHash fields of the version file at `path`
/// with `app` (non-empty fields only; appVersion through
/// [`effective_app_version`] with the region's `pin_patch_to_zero`).
/// Returns whether the file changed. Callers must hold the region's version
/// lock. Used when another node's identity is authoritative: the account
/// node for a remote-account producer, the owner node for a syncer.
pub(crate) async fn persist_app_identity(
    pin_patch_to_zero: bool,
    path: &str,
    app: &AppIdentity,
) -> Result<bool, AppError> {
    // A partial identity must never replace a missing or unreadable version
    // file with a two-field stub: refuse and leave the file untouched.
    let data = tokio::fs::read(path)
        .await
        .map_err(|e| AppError::IoError(format!("version file {path}: {e}")))?;
    let mut existing: serde_json::Map<String, serde_json::Value> = sonic_rs::from_slice(&data)
        .map_err(|e| AppError::ParseError(format!("version file {path}: {e}")))?;
    let mut changed = false;
    if !app.app_version.trim().is_empty() {
        let version = effective_app_version(pin_patch_to_zero, &app.app_version);
        if existing.get("appVersion").and_then(|v| v.as_str()) != Some(version.as_str()) {
            existing.insert("appVersion".to_string(), serde_json::Value::String(version));
            changed = true;
        }
    }
    if !app.app_hash.trim().is_empty()
        && existing.get("appHash").and_then(|v| v.as_str()) != Some(app.app_hash.as_str())
    {
        existing.insert(
            "appHash".to_string(),
            serde_json::Value::String(app.app_hash.clone()),
        );
        changed = true;
    }
    if !changed {
        return Ok(false);
    }
    if let Some(parent) = Path::new(path).parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let json =
        sonic_rs::to_string_pretty(&existing).map_err(|e| AppError::ParseError(e.to_string()))?;
    crate::client::helper::write_file_atomic(Path::new(path), json.as_bytes()).await?;
    Ok(true)
}

/// Whether another node's app identity may replace this node's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdoptDecision {
    /// Newer appVersion, nothing recorded locally yet, or the same appVersion
    /// with a different appHash.
    Adopt,
    /// Already the same identity (or nothing to take).
    Unchanged,
    /// Older appVersion: never roll back.
    Older,
    /// No appVersion to compare, or one side does not parse.
    Incomparable,
}

/// Decide whether `incoming` (a peer's identity, appVersion already through
/// the region's patch pin) may replace `local`. Only the app-identity push
/// and the registry's `PUT /v1/app` set an identity unconditionally; a peer's
/// copy can be stale (a push reaches the owner first), so adoption only moves
/// forward. The same appVersion with another appHash is adopted: both copies
/// come from the same authority for that version, and the peer's is the one a
/// login (or the owner's) actually used.
pub(crate) fn adopt_decision(local: &AppIdentity, incoming: &AppIdentity) -> AdoptDecision {
    let (local_version, local_hash) = (local.app_version.trim(), local.app_hash.trim());
    let (version, hash) = (incoming.app_version.trim(), incoming.app_hash.trim());
    if version.is_empty() {
        // A bare appHash cannot be placed against a version: only fill a gap.
        return if !hash.is_empty() && local_hash.is_empty() {
            AdoptDecision::Adopt
        } else if hash.is_empty() || hash == local_hash {
            AdoptDecision::Unchanged
        } else {
            AdoptDecision::Incomparable
        };
    }
    if local_version.is_empty() {
        return AdoptDecision::Adopt;
    }
    match cmp_version(version, local_version) {
        Ok(std::cmp::Ordering::Greater) => AdoptDecision::Adopt,
        Ok(std::cmp::Ordering::Less) => AdoptDecision::Older,
        Ok(std::cmp::Ordering::Equal) if !hash.is_empty() && hash != local_hash => {
            AdoptDecision::Adopt
        }
        Ok(std::cmp::Ordering::Equal) => AdoptDecision::Unchanged,
        Err(_) => AdoptDecision::Incomparable,
    }
}

/// Adopt a peer's app identity (`source` names it in the log: the account
/// node, the owner) into the version file at `path` when [`adopt_decision`]
/// allows it. Returns whether the file changed. Callers must hold the
/// region's version lock and refresh the running client's headers on `true`.
pub(crate) async fn adopt_peer_app_identity(
    region: ServerRegion,
    pin_patch_to_zero: bool,
    path: &str,
    incoming: &AppIdentity,
    source: &str,
) -> Result<bool, AppError> {
    let data = tokio::fs::read(path)
        .await
        .map_err(|e| AppError::IoError(format!("version file {path}: {e}")))?;
    let local: serde_json::Map<String, serde_json::Value> = sonic_rs::from_slice(&data)
        .map_err(|e| AppError::ParseError(format!("version file {path}: {e}")))?;
    let field = |key: &str| {
        local
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let local = AppIdentity {
        app_version: effective_app_version(pin_patch_to_zero, &field("appVersion")),
        app_hash: field("appHash"),
    };
    let incoming = AppIdentity {
        app_version: effective_app_version(pin_patch_to_zero, incoming.app_version.trim()),
        app_hash: incoming.app_hash.trim().to_string(),
    };
    let short = |hash: &str| hash.chars().take(16).collect::<String>();
    let region_name = region.as_str().to_uppercase();
    match adopt_decision(&local, &incoming) {
        AdoptDecision::Adopt => {
            let changed = persist_app_identity(pin_patch_to_zero, path, &incoming).await?;
            if changed {
                info!(
                    "{} Adopting {} app identity: appVersion {} -> {}, appHash {} -> {}",
                    region_name,
                    source,
                    local.app_version,
                    incoming.app_version,
                    short(&local.app_hash),
                    short(&incoming.app_hash)
                );
            }
            Ok(changed)
        }
        AdoptDecision::Unchanged => Ok(false),
        AdoptDecision::Older => {
            warn!(
                "{} Keeping appVersion {}: {} reports the older {} (never downgraded by a peer)",
                region_name, local.app_version, source, incoming.app_version
            );
            Ok(false)
        }
        AdoptDecision::Incomparable => {
            warn!(
                "{} Keeping app identity {} ({}): {} reports {:?} ({}), not comparable",
                region_name,
                local.app_version,
                short(&local.app_hash),
                source,
                incoming.app_version,
                short(&incoming.app_hash)
            );
            Ok(false)
        }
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
    base_url: String,
    token: String,
    http: reqwest::Client,
}

impl RemoteMasterSource {
    pub fn new(
        region: ServerRegion,
        config: &MasterRemoteSourceConfig,
        http: reqwest::Client,
    ) -> Self {
        Self {
            region,
            base_url: config.url.trim_end_matches('/').to_string(),
            token: config.token.clone(),
            http,
        }
    }

    /// Login on the account node; returns the version metadata as a
    /// LoginResponse (session token intentionally absent) plus the app
    /// identity that login used.
    async fn probe(&self) -> Result<RemoteProbe, AppError> {
        let resp = self
            .http
            .post(format!("{}/internal/login-probe", self.base_url))
            .bearer_auth(&self.token)
            .json(&LoginProbeRequest {
                server: self.region.as_str().to_string(),
            })
            .send()
            .await
            .map_err(|e| AppError::NetworkError(format!("login probe: {}", e)))?;
        if !resp.status().is_success() {
            return Err(AppError::NetworkError(format!(
                "login probe returned {}",
                resp.status()
            )));
        }
        let probe: LoginProbeResponse = resp
            .json()
            .await
            .map_err(|e| AppError::NetworkError(format!("login probe: {}", e)))?;
        if !probe.ok {
            return Err(AppError::from_kind(
                probe.kind.as_deref().unwrap_or(""),
                None,
                probe.message.unwrap_or_default(),
            ));
        }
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
    async fn fetch_split_to_file(&self, api_path: &str, dest: &Path) -> Result<u64, AppError> {
        let resp = self
            .http
            .post(format!("{}/internal/game-stream", self.base_url))
            .bearer_auth(&self.token)
            .json(&GameStreamRequest {
                server: self.region.as_str().to_string(),
                path: api_path.to_string(),
            })
            .send()
            .await
            .map_err(|e| AppError::NetworkError(format!("game stream: {}", e)))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(AppError::NetworkError(format!(
                "game stream returned {}",
                status
            )));
        }
        let is_json = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/json"));
        if is_json {
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| AppError::NetworkError(format!("game stream: {}", e)))?;
            let envelope: InternalApiResponse = serde_json::from_slice(&bytes)
                .map_err(|e| AppError::NetworkError(format!("game stream envelope: {}", e)))?;
            return Err(AppError::from_kind(
                envelope.kind.as_deref().unwrap_or(""),
                envelope.status,
                envelope.message.unwrap_or_default(),
            ));
        }
        // The relay forwards the game status out of band; anything but 200 is
        // not a master split and must not be decoded as one.
        let game_status = resp
            .headers()
            .get("x-haruki-game-status")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(200);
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
        stream_response_to_file(resp, dest, None).await
    }
}

/// Per-update scratch directory for encrypted payloads and their decrypted
/// msgpack twins; removed on drop so an aborted update leaves nothing behind.
struct StagingDir(PathBuf);

impl StagingDir {
    fn new(region: ServerRegion) -> Result<Self, AppError> {
        let path = std::env::temp_dir().join(format!(
            "haruki-master-{}-{}",
            region.as_str(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct MasterUpdater {
    pub region: ServerRegion,
    pub client: Arc<SekaiClient>,
    /// When set, master production borrows a peer's accounts (login probe +
    /// relayed split bytes) instead of this node's own sessions.
    remote_source: Option<RemoteMasterSource>,
    pub git_helper: Option<GitHelper>,
    pub asset_updater_servers: Vec<AssetUpdaterInfo>,
    http_client: reqwest::Client,
    update_lock: tokio::sync::Mutex<()>,
    /// Serializes version-file writes with the app-identity webhook for the same region
    /// so their read-modify-writes do not clobber each other's fields.
    version_lock: Arc<tokio::sync::Mutex<()>>,
    db: Option<sea_orm::DatabaseConnection>,
    /// Files ingested at once when `db` is set.
    ingest_concurrency: usize,
    /// Set when the last DB ingest failed. The next cron tick retries the ingest
    /// even if the master version is unchanged, so a transient DB failure does not
    /// leave the DB out of sync until the next upstream version bump.
    ingest_failed: std::sync::atomic::AtomicBool,
    /// Holds back a version whose production keeps failing.
    backoff: parking_lot::Mutex<VersionBackoff>,
}

impl MasterUpdater {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        region: ServerRegion,
        client: Arc<SekaiClient>,
        git_config: Option<&GitConfig>,
        proxy: Option<String>,
        asset_updater_servers: Vec<AssetUpdaterInfo>,
        db: Option<sea_orm::DatabaseConnection>,
        ingest_concurrency: usize,
        version_lock: Arc<tokio::sync::Mutex<()>>,
        remote_source: Option<RemoteMasterSource>,
    ) -> Self {
        let git_helper = git_config
            .filter(|c| c.enabled)
            .map(|c| GitHelper::new(c, proxy));

        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_default();

        Self {
            region,
            client,
            remote_source,
            git_helper,
            asset_updater_servers,
            http_client,
            update_lock: tokio::sync::Mutex::new(()),
            version_lock,
            db,
            ingest_concurrency,
            ingest_failed: std::sync::atomic::AtomicBool::new(false),
            backoff: parking_lot::Mutex::new(VersionBackoff::default()),
        }
    }

    pub async fn check_update(&self) {
        let _lock = match self.update_lock.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                info!(
                    "{} Master update check already in progress, skipping...",
                    self.region.as_str().to_uppercase()
                );
                return;
            }
        };
        let started = std::time::Instant::now();
        let result = self.run_update_check().await;
        crate::telemetry::master_run(self.region, result, started.elapsed());
    }

    /// One update check under the update lock.
    async fn run_update_check(&self) -> crate::telemetry::MasterRunResult {
        use crate::telemetry::MasterRunResult;
        info!(
            "{} Checking for master data updates...",
            self.region.as_str().to_uppercase()
        );
        let current_version = match self.client.version_helper.load().await {
            Ok(v) => v,
            Err(e) => {
                error!(
                    "{} Failed to load version file: {}",
                    self.region.as_str().to_uppercase(),
                    e
                );
                return MasterRunResult::Failed;
            }
        };
        let started = std::time::Instant::now();
        let Some((session, login_response, remote_app)) = self.load_login_context().await else {
            return MasterRunResult::Failed;
        };
        let (need_master_update, need_asset_update, need_version_save) =
            self.required_updates(&login_response, &current_version);
        let key = VersionKey::of(&login_response);
        let retry_ingest = self
            .ingest_failed
            .load(std::sync::atomic::Ordering::Relaxed);
        if !(need_master_update || need_asset_update || need_version_save || retry_ingest) {
            // Nothing to produce: whatever failed before is moot now.
            self.backoff.lock().succeeded();
        } else if let Some((failures, wait)) = self.backoff.lock().holds(&key, started) {
            info!(
                "{} Production of dataVersion {} failed {} time(s); next attempt in {} s",
                self.region.as_str().to_uppercase(),
                login_response.data_version,
                failures,
                wait.as_secs()
            );
            return MasterRunResult::Backoff;
        }
        let result = self
            .produce(
                session,
                &login_response,
                remote_app,
                current_version,
                (need_master_update, need_asset_update, need_version_save),
            )
            .await;
        match result {
            MasterRunResult::Failed => {
                let wait = self.backoff.lock().failed(&key, started);
                warn!(
                    "{} Holding back dataVersion {} for {} s after the failure",
                    self.region.as_str().to_uppercase(),
                    login_response.data_version,
                    wait.as_secs()
                );
            }
            _ => self.backoff.lock().succeeded(),
        }
        result
    }

    /// Everything after the version check: asset updaters, download,
    /// decode, save and publish.
    async fn produce(
        &self,
        session: Option<Arc<AccountSession>>,
        login_response: &LoginResponse,
        remote_app: Option<AppIdentity>,
        current_version: VersionInfo,
        (need_master_update, need_asset_update, need_version_save): (bool, bool, bool),
    ) -> crate::telemetry::MasterRunResult {
        use crate::telemetry::MasterRunResult;
        if need_asset_update {
            let app_version = self.login_app_version(remote_app.as_ref());
            self.call_all_asset_updaters(
                &login_response.asset_version,
                &login_response.asset_hash,
                &app_version,
            )
            .await;
        }
        let retry_ingest = !need_master_update
            && self
                .ingest_failed
                .load(std::sync::atomic::Ordering::Relaxed);
        if retry_ingest {
            warn!(
                "{} Previous DB ingest failed; re-running master update for the current version...",
                self.region.as_str().to_uppercase()
            );
        }
        if need_master_update || retry_ingest {
            self.log_master_update(login_response, need_master_update);
            if let Err(e) = self
                .update_master_data(session.as_deref(), login_response)
                .await
            {
                error!(
                    "{} Failed to update master data: {}",
                    self.region.as_str().to_uppercase(),
                    e
                );
                return MasterRunResult::Failed;
            }
        }
        if need_version_save {
            if let Err(e) = self
                .save_publish_and_notify(
                    current_version,
                    login_response,
                    remote_app.as_ref(),
                    need_master_update,
                )
                .await
            {
                error!(
                    "{} Failed to save version file: {}",
                    self.region.as_str().to_uppercase(),
                    e
                );
                return MasterRunResult::Failed;
            }
        }
        info!(
            "{} Master data check complete",
            self.region.as_str().to_uppercase()
        );
        if need_master_update {
            MasterRunResult::Ok
        } else {
            MasterRunResult::NoChange
        }
    }

    /// Login (locally or via the remote probe) and return the session used
    /// (local only), the login metadata, and the account node's app identity
    /// (remote only).
    async fn load_login_context(
        &self,
    ) -> Option<(
        Option<Arc<AccountSession>>,
        LoginResponse,
        Option<AppIdentity>,
    )> {
        if let Some(remote) = &self.remote_source {
            return match remote.probe().await {
                Ok(probe) => Some((None, probe.login, Some(probe.app))),
                Err(e) => {
                    error!(
                        "{} Remote login probe failed: {}",
                        self.region.as_str().to_uppercase(),
                        e
                    );
                    None
                }
            };
        }
        let session = self.client.get_session().or_else(|| {
            error!(
                "{} No session available",
                self.region.as_str().to_uppercase()
            );
            None
        })?;
        let _api_guard = session.lock_api().await;
        let login = self.login_with_version_refresh(&session).await?;
        let metadata = match self
            .client
            .resolve_login_version_metadata(&session, login)
            .await
        {
            Ok(metadata) => metadata,
            Err(e) => {
                error!(
                    "{} Failed to fetch login metadata: {}",
                    self.region.as_str().to_uppercase(),
                    e
                );
                return None;
            }
        };
        drop(_api_guard);
        Some((Some(session), metadata, None))
    }

    async fn login_with_version_refresh(&self, session: &AccountSession) -> Option<LoginResponse> {
        match self.client.probe_login_locked(session).await {
            Ok(response) => Some(response),
            Err(AppError::UpgradeRequired) => {
                warn!(
                    "{} Server upgrade required during check_update login, refreshing version...",
                    self.region.as_str().to_uppercase()
                );
                if let Err(e) = self.client.refresh_version().await {
                    error!(
                        "{} Failed to refresh version: {}",
                        self.region.as_str().to_uppercase(),
                        e
                    );
                    return None;
                }
                self.client
                    .probe_login_locked(session)
                    .await
                    .map_err(|e| {
                        error!(
                            "{} Failed to login after version refresh: {}",
                            self.region.as_str().to_uppercase(),
                            e
                        );
                    })
                    .ok()
            }
            Err(e) => {
                error!(
                    "{} Failed to login: {}",
                    self.region.as_str().to_uppercase(),
                    e
                );
                None
            }
        }
    }

    fn required_updates(&self, login: &LoginResponse, current: &VersionInfo) -> (bool, bool, bool) {
        if self.region.is_cp_server() {
            let (master, asset) = self.check_cp_versions(login, current);
            return (master, asset, master || asset);
        }
        if login.data_version.trim().is_empty()
            || login.asset_version.trim().is_empty()
            || login.cdn_version <= 0
        {
            warn!(
                "{} Ignoring incomplete Nuverse version metadata: dataVersion_present={}, assetVersion_present={}, cdnVersion={}",
                self.region.as_str().to_uppercase(),
                !login.data_version.trim().is_empty(),
                !login.asset_version.trim().is_empty(),
                login.cdn_version
            );
        }
        check_nuverse_versions(login, current)
    }

    fn log_master_update(&self, login: &LoginResponse, is_new_version: bool) {
        if !is_new_version {
            return;
        }
        let region = self.region.as_str().to_uppercase();
        if self.region.is_cp_server() {
            info!("{} New master data version: {}", region, login.data_version);
        } else {
            info!(
                "{} New master data version (cdnVersion: {})",
                region, login.cdn_version
            );
        }
    }

    async fn save_publish_and_notify(
        &self,
        current: VersionInfo,
        login: &LoginResponse,
        remote_app: Option<&AppIdentity>,
        notify_peers: bool,
    ) -> Result<(), AppError> {
        if let Some(app) = remote_app.filter(|app| app.is_known()) {
            self.adopt_app_identity(app).await?;
        }
        let new_version = VersionInfo {
            app_version: current.app_version,
            app_hash: current.app_hash,
            data_version: login.data_version.clone(),
            asset_version: login.asset_version.clone(),
            asset_hash: login.asset_hash.clone(),
            cdn_version: login.cdn_version,
        };
        let data_version = self
            .save_and_apply_version(&new_version)
            .await?
            .data_version;
        crate::telemetry::master_data_version(self.region, &data_version);
        self.push_master_changes(&data_version).await;
        if notify_peers {
            self.notify_sync_peers(&data_version).await;
        }
        Ok(())
    }

    /// Record the account node's app identity in this node's version file
    /// before the version merge, so the committed snapshot carries the
    /// appVersion/appHash the master was actually produced with. The on-disk
    /// values otherwise win the merge (they are owned by the app-identity
    /// push), so this is an explicit override, taken under the same lock, and
    /// only forward: an account node that has not received a push yet must
    /// not roll this node back (see [`adopt_decision`]). Returns whether the
    /// identity changed.
    async fn adopt_app_identity(&self, app: &AppIdentity) -> Result<bool, AppError> {
        let _guard = self.version_lock.lock().await;
        adopt_peer_app_identity(
            self.region,
            self.client.config.pin_app_version_patch_to_zero,
            &self.client.config.version_path,
            app,
            "account node",
        )
        .await
    }

    async fn push_master_changes(&self, data_version: &str) {
        let Some(git_helper) = self.git_helper.clone() else {
            return;
        };
        let master_dir = self.client.config.master_dir.clone();
        let data_version = data_version.to_string();
        let region = self.region.as_str().to_uppercase();
        let push = tokio::task::spawn_blocking(move || {
            git_helper.push_changes(&master_dir, &data_version)
        })
        .await;
        match push {
            Ok(Ok(true)) => info!("{} Git pushed changes successfully", region),
            Ok(Ok(false)) => {}
            Ok(Err(e)) => error!("{} Git push failed: {}", region, e),
            Err(e) => error!("{} Git push task failed: {}", region, e),
        }
    }

    fn check_cp_versions(
        &self,
        login: &crate::client::LoginResponse,
        current: &VersionInfo,
    ) -> (bool, bool) {
        // A version string that fails to parse must not silently freeze updates
        // forever: log it, and treat "different and unparseable" as an update.
        let compare_or_differ = |what: &str, new: &str, cur: &str| -> bool {
            if new.trim().is_empty() {
                warn!(
                    "{} Ignoring empty {} version from login",
                    self.region.as_str().to_uppercase(),
                    what
                );
                return false;
            }
            match compare_version(new, cur) {
                Ok(newer) => newer,
                Err(e) => {
                    warn!(
                        "{} Failed to compare {} versions ({:?} vs {:?}): {}; \
treating difference as an update",
                        self.region.as_str().to_uppercase(),
                        what,
                        new,
                        cur,
                        e
                    );
                    new != cur
                }
            }
        };
        let need_master = compare_or_differ("data", &login.data_version, &current.data_version);
        let need_asset = compare_or_differ("asset", &login.asset_version, &current.asset_version);

        (need_master, need_asset)
    }

    /// The appVersion the current check logged in with: the account node's
    /// (as this node will store it) for a remote login, else the one the
    /// local client sent. Empty when unknown.
    fn login_app_version(&self, remote_app: Option<&AppIdentity>) -> String {
        match remote_app {
            Some(app) if !app.app_version.trim().is_empty() => effective_app_version(
                self.client.config.pin_app_version_patch_to_zero,
                app.app_version.trim(),
            ),
            Some(_) => String::new(),
            None => self.client.version_helper.get().app_version.clone(),
        }
    }

    async fn call_all_asset_updaters(
        &self,
        asset_version: &str,
        asset_hash: &str,
        app_version: &str,
    ) {
        let targets: Vec<&AssetUpdaterInfo> = self
            .asset_updater_servers
            .iter()
            .filter(|info| info.accepts(self.region))
            .collect();
        if targets.is_empty() {
            return;
        }
        info!(
            "{} Calling {} of {} asset updater server(s)...",
            self.region.as_str().to_uppercase(),
            targets.len(),
            self.asset_updater_servers.len()
        );
        let payload = AssetUpdaterPayload {
            region: self.region.as_str().to_string(),
            asset_version: asset_version.to_string(),
            asset_hash: asset_hash.to_string(),
            dry_run: false,
            app_version: app_version.to_string(),
        };
        let futures: Vec<_> = targets
            .into_iter()
            .map(|info| self.call_asset_updater(info, &payload))
            .collect();
        futures::future::join_all(futures).await;
        info!(
            "{} Asset updater calls complete",
            self.region.as_str().to_uppercase()
        );
    }

    async fn call_asset_updater(&self, info: &AssetUpdaterInfo, payload: &AssetUpdaterPayload) {
        let endpoint = &info.url;
        let mut conflict_retries = 0u8;
        loop {
            let mut req = self
                .http_client
                .post(endpoint)
                .header("Content-Type", "application/json")
                .header(
                    "User-Agent",
                    format!("Haruki-Sekai-API/{}", env!("CARGO_PKG_VERSION")),
                );
            if !info.authorization.is_empty() {
                req = req.header("Authorization", format!("Bearer {}", info.authorization));
            }
            let result = req.json(payload).send().await;
            match result {
                Ok(resp) => {
                    if resp.status().as_u16() == 409 {
                        let body = resp.text().await.unwrap_or_default();
                        if is_region_disabled_conflict(&body) {
                            warn!(
                                "{} Asset updater {} does not accept this region (409: {}); skipping. \
                                 Set `regions` on this asset_updater_servers entry to avoid the call",
                                self.region.as_str().to_uppercase(),
                                endpoint,
                                body.chars().take(200).collect::<String>()
                            );
                            return;
                        }
                        if conflict_retries >= ASSET_UPDATER_MAX_CONFLICT_RETRIES {
                            warn!(
                                "{} Asset updater call to {} kept returning 409; giving up after {} retries",
                                self.region.as_str().to_uppercase(),
                                endpoint,
                                ASSET_UPDATER_MAX_CONFLICT_RETRIES
                            );
                            return;
                        }
                        conflict_retries += 1;
                        warn!(
                            "{} Asset updater call to {} returned 409; retry {}/{} in {}s",
                            self.region.as_str().to_uppercase(),
                            endpoint,
                            conflict_retries,
                            ASSET_UPDATER_MAX_CONFLICT_RETRIES,
                            ASSET_UPDATER_CONFLICT_RETRY_DELAY_SECS
                        );
                        tokio::time::sleep(Duration::from_secs(
                            ASSET_UPDATER_CONFLICT_RETRY_DELAY_SECS,
                        ))
                        .await;
                        continue;
                    }
                    if !resp.status().is_success() {
                        warn!(
                            "{} Asset updater call to {} returned status {}",
                            self.region.as_str().to_uppercase(),
                            endpoint,
                            resp.status()
                        );
                    }
                    return;
                }
                Err(e) => {
                    warn!(
                        "{} Asset updater call to {} failed: {}",
                        self.region.as_str().to_uppercase(),
                        endpoint,
                        e
                    );
                    return;
                }
            }
        }
    }

    async fn update_master_data(
        &self,
        session: Option<&crate::client::AccountSession>,
        login: &crate::client::LoginResponse,
    ) -> Result<(), crate::error::AppError> {
        info!(
            "{} Downloading master data...",
            self.region.as_str().to_uppercase()
        );
        let master_dir = &self.client.config.master_dir;
        tokio::fs::create_dir_all(master_dir).await?;
        let produced = self
            .download_master_files(session, login, master_dir)
            .await?;
        self.prune_stale_files(master_dir, produced).await?;
        self.ingest_master_files(master_dir).await;
        info!(
            "{} Master data updated",
            self.region.as_str().to_uppercase()
        );
        Ok(())
    }

    /// Download every payload of this update (CP: one per master split;
    /// Nuverse: the single CDN blob) into a staging directory and decode each
    /// one table by table into `master_dir`. Only one payload is staged at a
    /// time and the in-memory footprint is bounded by the largest table.
    /// Returns the names of every file the update wrote (union over splits).
    async fn download_master_files(
        &self,
        session: Option<&AccountSession>,
        login: &LoginResponse,
        master_dir: &str,
    ) -> Result<std::collections::HashSet<String>, AppError> {
        let staging = StagingDir::new(self.region)?;
        let mut produced = std::collections::HashSet::new();
        if self.region.is_cp_server() {
            let paths: Vec<String> = login
                .suite_master_split_path
                .iter()
                .map(|p| {
                    if p.starts_with('/') {
                        p.clone()
                    } else {
                        format!("/{}", p)
                    }
                })
                .collect();
            for (index, api_path) in paths.iter().enumerate() {
                let cipher = staging.file(&format!("split-{}.bin", index));
                let bytes = if let Some(ref remote) = self.remote_source {
                    self.download_cp_master_split_remote(remote, api_path, &cipher)
                        .await?
                } else {
                    let session = session.ok_or_else(|| {
                        AppError::Internal("no session for local master download".to_string())
                    })?;
                    self.download_cp_master_split(session, api_path, &cipher)
                        .await?
                };
                crate::telemetry::master_download_bytes(self.region, bytes);
                produced.extend(self.decode_master_payload(&cipher, master_dir).await?);
                let _ = tokio::fs::remove_file(&cipher).await;
            }
        } else {
            let url = format!(
                "{}/master-data-{}.info",
                self.client.config.nuverse_master_data_url, login.cdn_version
            );
            let cipher = staging.file("nuverse.bin");
            let bytes = self.download_nuverse_master(&url, &cipher).await?;
            crate::telemetry::master_download_bytes(self.region, bytes);
            produced.extend(self.decode_master_payload(&cipher, master_dir).await?);
        }
        Ok(produced)
    }

    /// Decrypt a staged payload through a streaming reader and walk it
    /// table by table (rows streamed for array tables) into `master_dir`,
    /// with Nuverse schema restoration when this region has a schema store.
    /// Runs on the blocking pool; the in-memory footprint is one row of the
    /// largest table plus fixed buffers. Returns the names of the files written.
    async fn decode_master_payload(
        &self,
        cipher_path: &Path,
        master_dir: &str,
    ) -> Result<std::collections::HashSet<String>, AppError> {
        let config = &self.client.config;
        let cryptor = if config.master_aes_key_hex.is_empty() && config.master_aes_iv_hex.is_empty()
        {
            self.client.cryptor.clone()
        } else {
            crate::crypto::SekaiCryptor::from_hex(
                &config.master_aes_key_hex,
                &config.master_aes_iv_hex,
            )?
        };
        let schema = if self.region.is_cp_server() {
            None
        } else {
            self.client.nuverse_schema_store.clone()
        };
        let cipher_path = cipher_path.to_path_buf();
        let master_dir = PathBuf::from(master_dir);
        let region_upper = self.region.as_str().to_uppercase();
        let permit = DECODE_GATE
            .acquire()
            .await
            .map_err(|e| AppError::Internal(format!("master decode gate: {}", e)))?;
        tokio::task::spawn_blocking(move || -> Result<std::collections::HashSet<String>, AppError> {
            let _permit = permit;
            let cipher_len = std::fs::metadata(&cipher_path)?.len();
            let reader = cryptor.decrypt_reader(std::io::BufReader::with_capacity(
                1 << 20,
                std::fs::File::open(&cipher_path)?,
            ));
            let mut writer = MasterTableWriter::new(&master_dir, &region_upper, schema.as_deref());
            let tables = walk_master_payload(reader, &mut writer)?;
            info!(
                "{} Decoded {} master tables from {} encrypted bytes ({} files written, {} skipped)",
                region_upper,
                tables,
                cipher_len,
                writer.written(),
                writer.skipped()
            );
            Ok(writer.take_produced())
        })
        .await
        .map_err(|e| AppError::Internal(format!("master decode task: {}", e)))?
    }

    /// Delete master files the complete dump just written did not produce
    /// (see `updater::prune`). Only reached after every payload of the update
    /// decoded successfully, and before the version save / git commit.
    async fn prune_stale_files(
        &self,
        master_dir: &str,
        produced: std::collections::HashSet<String>,
    ) -> Result<(), AppError> {
        let policy = super::prune::PrunePolicy::for_producer(&self.client.config, self.region);
        let master_dir = PathBuf::from(master_dir);
        let version_path = self.client.config.version_path.clone();
        let region_upper = self.region.as_str().to_uppercase();
        tokio::task::spawn_blocking(move || {
            super::prune::prune_stale_master_files(
                &master_dir,
                &version_path,
                &produced,
                &policy,
                &region_upper,
            )
        })
        .await
        .map_err(|e| AppError::Internal(format!("prune task: {}", e)))??;
        Ok(())
    }

    async fn ingest_master_files(&self, master_dir: &str) {
        let Some(db) = self.db.clone() else {
            return;
        };
        let region = self.region.as_str().to_uppercase();
        info!(
            "{} Starting database ingestion for new master data...",
            region
        );
        let ingest_ok = match crate::ingest_engine::IngestionEngine::new(db).await {
            Ok(engine) => {
                let engine = engine.with_concurrency(self.ingest_concurrency);
                self.run_ingestion(&engine, master_dir, &region).await
            }
            Err(e) => {
                error!(
                    "{} Failed to initialize ingestion engine (skipping DB ingest; will retry on the next cron tick): {e:#}",
                    region
                );
                false
            }
        };
        self.ingest_failed
            .store(!ingest_ok, std::sync::atomic::Ordering::Relaxed);
    }

    async fn run_ingestion(
        &self,
        engine: &crate::ingest_engine::IngestionEngine,
        master_dir: &str,
        region_upper: &str,
    ) -> bool {
        let region = self.region.as_str().to_lowercase();
        match engine.ingest_master_data(master_dir, &region).await {
            Ok(()) => {
                info!(
                    "{} Master Data successfully ingested into database",
                    region_upper
                );
                true
            }
            Err(e) => {
                error!(
                    "{} Master Data DB ingestion failed (files saved; git mirror and version unaffected; will retry on the next cron tick): {e:#}",
                    region_upper
                );
                false
            }
        }
    }

    /// Download the Nuverse master blob into `dest` with a bounded retry. The
    /// body streams to disk; decoding happens in `decode_master_payload`.
    async fn download_nuverse_master(&self, url: &str, dest: &Path) -> Result<u64, AppError> {
        let region = self.region.as_str().to_uppercase();
        let http_client = &self.client.http_client;
        let mut last_err = AppError::NetworkError("Nuverse master download failed".to_string());
        for attempt in 1..=CP_MASTER_SPLIT_MAX_RETRIES {
            // The client's own total timeout suits API calls, not a blob of
            // tens of megabytes: bound the headers and the progress instead.
            let request = http_client
                .get(url)
                .timeout(Duration::from_secs(MASTER_TOTAL_TIMEOUT_SECS));
            let sent = tokio::time::timeout(
                Duration::from_secs(MASTER_HEADER_TIMEOUT_SECS),
                request.send(),
            )
            .await;
            match sent {
                Ok(Ok(resp)) if resp.status().is_success() => {
                    let stall = Duration::from_secs(MASTER_STALL_TIMEOUT_SECS);
                    match stream_response_to_file(resp, dest, Some(stall)).await {
                        Ok(len) => return Ok(len),
                        Err(e) => last_err = e,
                    }
                }
                Ok(Ok(resp)) => {
                    last_err = AppError::NetworkError(format!(
                        "Nuverse master download returned HTTP {} for {}",
                        resp.status(),
                        url
                    ));
                }
                Ok(Err(e)) => last_err = AppError::NetworkError(e.to_string()),
                Err(_) => {
                    last_err = AppError::NetworkError(
                        "timed out waiting for response headers".to_string(),
                    );
                }
            }
            if attempt < CP_MASTER_SPLIT_MAX_RETRIES {
                warn!(
                    "{} Nuverse master download attempt {}/{} failed: {}; retrying...",
                    region, attempt, CP_MASTER_SPLIT_MAX_RETRIES, last_err
                );
                tokio::time::sleep(Duration::from_secs(CP_MASTER_SPLIT_RETRY_DELAY_SECS)).await;
            }
        }
        Err(last_err)
    }

    async fn download_cp_master_split_remote(
        &self,
        remote: &RemoteMasterSource,
        api_path: &str,
        dest: &Path,
    ) -> Result<u64, AppError> {
        let mut last_err =
            AppError::NetworkError("remote master split download failed".to_string());
        for attempt in 1..=CP_MASTER_SPLIT_MAX_RETRIES {
            match remote.fetch_split_to_file(api_path, dest).await {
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
    }

    /// Download one CP master split with this node's own session, streaming
    /// the encrypted body into `dest`. Session/version recovery (403 relogin,
    /// 426 version refresh) is handled inside the raw GET; only transport
    /// errors are retried here.
    async fn download_cp_master_split(
        &self,
        session: &AccountSession,
        api_path: &str,
        dest: &Path,
    ) -> Result<u64, AppError> {
        let region = self.region.as_str().to_uppercase();
        for attempt in 1..=CP_MASTER_SPLIT_MAX_RETRIES {
            let result = async {
                let resp = self
                    .client
                    .get_game_api_raw_with_session(
                        session,
                        api_path,
                        crate::client::RawTimeouts {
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

    /// Persist the master/asset version fields, preserving whatever
    /// `appVersion`/`appHash` are currently on disk: those belong to the
    /// app-identity webhook, and our in-memory copy may be minutes stale (snapshotted
    /// before a long download), so overwriting them here would revert a
    /// concurrent app-hash update. Returns the merged state as written.
    async fn save_and_apply_version(
        &self,
        version: &VersionInfo,
    ) -> Result<VersionInfo, crate::error::AppError> {
        // Serialize with the app-identity webhook so neither clobbers the other's fields.
        let _guard = self.version_lock.lock().await;
        let merged = persist_version_file(
            self.region,
            self.client.config.pin_app_version_patch_to_zero,
            &self.client.config.version_path,
            version,
        )
        .await?;
        // Serving requests need the published data and asset headers even when
        // the app identity is unchanged. Apply while the version lock is held.
        self.client.apply_version(merged.clone());
        Ok(merged)
    }

    /// Webhook peer nodes that pull this region's master data from us, so they
    /// sync immediately instead of waiting for their fallback poll. Best-effort:
    /// failures are logged and covered by the peers' polling.
    async fn notify_sync_peers(&self, data_version: &str) {
        notify_sync_peers(
            &self.http_client,
            self.region,
            &self.client.config.master_sync.notify,
            data_version,
        )
        .await;
    }
}

/// Send `POST /internal/master-updated` to every `peers` entry (the region's
/// `master_sync.notify`), so pulling nodes and the registry re-check now
/// instead of at their next poll. Best-effort: failures are only logged.
pub(crate) async fn notify_sync_peers(
    http: &reqwest::Client,
    region: ServerRegion,
    peers: &[crate::config::MasterSyncPeer],
    data_version: &str,
) {
    if peers.is_empty() {
        return;
    }
    let payload = serde_json::json!({
        "server": region.as_str(),
        "dataVersion": data_version,
    });
    for peer in peers {
        let endpoint = format!("{}/internal/master-updated", peer.url.trim_end_matches('/'));
        let mut req = http.post(&endpoint).json(&payload);
        if !peer.token.is_empty() {
            req = req.bearer_auth(&peer.token);
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => info!(
                "{} Notified sync peer {}",
                region.as_str().to_uppercase(),
                peer.url
            ),
            Ok(resp) => warn!(
                "{} Sync peer {} returned {}",
                region.as_str().to_uppercase(),
                peer.url,
                resp.status()
            ),
            Err(e) => warn!(
                "{} Failed to notify sync peer {}: {}",
                region.as_str().to_uppercase(),
                peer.url,
                e
            ),
        }
    }
}

/// Merge `version` into the on-disk version file at `path` and write it
/// atomically, plus a `<dataVersion>.json` snapshot next to it. Callers must
/// hold the region's version lock. Shared by the master updater (own download)
/// and the master syncer (pulled from a peer node).
pub(crate) async fn persist_version_file(
    region: ServerRegion,
    pin_patch_to_zero: bool,
    path: &str,
    version: &VersionInfo,
) -> Result<VersionInfo, crate::error::AppError> {
    if let Some(parent) = Path::new(path).parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut existing: serde_json::Map<String, serde_json::Value> = if Path::new(path).exists() {
        let data = tokio::fs::read(path).await?;
        sonic_rs::from_slice(&data).unwrap_or_default()
    } else {
        serde_json::Map::new()
    };
    let merged_version = merge_version_state(region, pin_patch_to_zero, &mut existing, version);
    let json = sonic_rs::to_string_pretty(&existing)
        .map_err(|e| crate::error::AppError::ParseError(e.to_string()))?;
    crate::client::helper::write_file_atomic(Path::new(path), json.as_bytes()).await?;
    // The versioned snapshot filename embeds a server-supplied string; refuse
    // anything that could escape the version directory.
    if is_safe_path_component(&merged_version.data_version) {
        let dir = Path::new(path).parent().unwrap_or(Path::new("."));
        let versioned_path = dir.join(format!("{}.json", merged_version.data_version));
        crate::client::helper::write_file_atomic(&versioned_path, json.as_bytes()).await?;
    } else {
        warn!(
            "{} Skipping versioned snapshot: dataVersion {:?} is not a safe filename",
            region.as_str().to_uppercase(),
            merged_version.data_version
        );
    }
    Ok(merged_version)
}

fn check_nuverse_versions(login: &LoginResponse, current: &VersionInfo) -> (bool, bool, bool) {
    let need_cdn_update = login.cdn_version > current.cdn_version;
    let need_asset_update = need_cdn_update && !login.asset_version.trim().is_empty();
    let need_data_version_save =
        !login.data_version.trim().is_empty() && login.data_version != current.data_version;
    let need_version_save = need_cdn_update || need_data_version_save;
    (need_cdn_update, need_asset_update, need_version_save)
}

fn non_empty_or_existing(
    incoming: &str,
    existing: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> String {
    if !incoming.trim().is_empty() {
        return incoming.to_string();
    }
    existing
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_default()
        .to_string()
}

fn existing_or_non_empty(
    existing: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    fallback: &str,
) -> String {
    existing
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            if fallback.trim().is_empty() {
                ""
            } else {
                fallback
            }
        })
        .to_string()
}

fn merge_version_state(
    region: ServerRegion,
    pin_patch_to_zero: bool,
    existing: &mut serde_json::Map<String, serde_json::Value>,
    incoming: &VersionInfo,
) -> VersionInfo {
    // The app-identity webhook owns these two fields, so the on-disk values win unless
    // they are empty. appVersion still goes through the region's patch pin.
    let app_version = effective_app_version(
        pin_patch_to_zero,
        &existing_or_non_empty(existing, "appVersion", &incoming.app_version),
    );
    let app_hash = existing_or_non_empty(existing, "appHash", &incoming.app_hash);
    let data_version = non_empty_or_existing(&incoming.data_version, existing, "dataVersion");
    let asset_version = non_empty_or_existing(&incoming.asset_version, existing, "assetVersion");
    // Nuverse legitimately returns an empty assetHash. CP servers do not, so an
    // empty CP value is treated as missing and preserves the previous hash.
    let asset_hash = if region.is_cp_server() {
        non_empty_or_existing(&incoming.asset_hash, existing, "assetHash")
    } else {
        incoming.asset_hash.clone()
    };
    let cdn_version = if incoming.cdn_version > 0 {
        incoming.cdn_version
    } else {
        existing
            .get("cdnVersion")
            .and_then(|value| value.as_i64())
            .and_then(|value| i32::try_from(value).ok())
            .filter(|value| *value > 0)
            .unwrap_or_default()
    };

    existing.insert(
        "appVersion".to_string(),
        serde_json::Value::String(app_version.clone()),
    );
    existing.insert(
        "appHash".to_string(),
        serde_json::Value::String(app_hash.clone()),
    );
    existing.insert(
        "dataVersion".to_string(),
        serde_json::Value::String(data_version.clone()),
    );
    existing.insert(
        "assetVersion".to_string(),
        serde_json::Value::String(asset_version.clone()),
    );
    existing.insert(
        "assetHash".to_string(),
        serde_json::Value::String(asset_hash.clone()),
    );
    existing.insert(
        "cdnVersion".to_string(),
        serde_json::Value::Number(cdn_version.into()),
    );

    VersionInfo {
        app_version,
        app_hash,
        data_version,
        asset_version,
        asset_hash,
        cdn_version,
    }
}

/// True if `s` can be safely embedded in a filename within the intended
/// directory: non-empty, no path separators, and not a dot-relative component.
pub(crate) fn is_safe_path_component(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
}

#[cfg(test)]
#[path = "master_fixture_tests.rs"]
mod fixture_tests;

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::Response;
    use axum::Router;
    use serde_json::Value as JsonValue;

    use super::*;

    const KEY: &str = "00112233445566778899aabbccddeeff";
    const IV: &str = "ffeeddccbbaa99887766554433221100";

    #[derive(Clone)]
    struct Reply {
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
    }

    async fn handler(State(reply): State<Reply>) -> Response<Body> {
        Response::builder()
            .status(reply.status)
            .header("content-type", reply.content_type)
            .body(Body::from(reply.body))
            .unwrap()
    }

    async fn spawn_server(reply: Reply) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().fallback(handler).with_state(reply);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), task)
    }

    #[derive(Clone)]
    struct UpdateReply {
        probe: Vec<u8>,
        master: Vec<u8>,
    }

    async fn update_handler(
        State(reply): State<UpdateReply>,
        uri: axum::http::Uri,
    ) -> Response<Body> {
        if uri.path().ends_with("/internal/login-probe") {
            Response::builder()
                .header("content-type", "application/json")
                .body(Body::from(reply.probe))
                .unwrap()
        } else {
            Response::builder()
                .header("content-type", "application/octet-stream")
                .body(Body::from(reply.master))
                .unwrap()
        }
    }

    async fn spawn_update_server(reply: UpdateReply) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().fallback(update_handler).with_state(reply);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), task)
    }

    fn temp_dir() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("haruki_master_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    async fn make_updater(
        region: ServerRegion,
        api_url: &str,
        root: &std::path::Path,
        asset_updaters: Vec<AssetUpdaterInfo>,
    ) -> MasterUpdater {
        let mut config: crate::config::ServerConfig = serde_yaml::from_str("{}").unwrap();
        config.api_url = api_url.to_string();
        config.nuverse_master_data_url = api_url.to_string();
        config.aes_key_hex = KEY.to_string();
        config.aes_iv_hex = IV.to_string();
        config.master_dir = root.join("master").to_string_lossy().into_owned();
        config.account_dir = root.join("accounts").to_string_lossy().into_owned();
        config.version_path = root.join("version.json").to_string_lossy().into_owned();
        config.prune_pending_path = root
            .join("prune-pending.json")
            .to_string_lossy()
            .into_owned();
        std::fs::create_dir_all(&config.account_dir).unwrap();
        std::fs::write(
            &config.version_path,
            sonic_rs::to_string(&version_info()).unwrap(),
        )
        .unwrap();
        let client = SekaiClient::new(
            region,
            config,
            None,
            None,
            SekaiClient::build_http_client(None).unwrap(),
            None,
        )
        .await
        .unwrap();
        MasterUpdater::new(
            region,
            Arc::new(client),
            None,
            None,
            asset_updaters,
            None,
            crate::ingest_engine::DEFAULT_INGEST_CONCURRENCY,
            Arc::new(tokio::sync::Mutex::new(())),
            None,
        )
    }

    fn version_info() -> VersionInfo {
        VersionInfo {
            app_version: "6.0.2".to_string(),
            app_hash: "app-hash".to_string(),
            data_version: "6.0.0.48".to_string(),
            asset_version: "6.0.0.1".to_string(),
            asset_hash: "stale-asset-hash".to_string(),
            cdn_version: 159,
        }
    }

    fn login_response() -> LoginResponse {
        LoginResponse {
            session_token: String::new(),
            data_version: String::new(),
            asset_version: String::new(),
            asset_hash: String::new(),
            suite_master_split_path: Vec::new(),
            cdn_version: 0,
            user_registration: None,
        }
    }

    #[test]
    fn empty_nuverse_data_version_does_not_trigger_save() {
        assert_eq!(
            check_nuverse_versions(&login_response(), &version_info()),
            (false, false, false)
        );
    }

    #[test]
    fn nuverse_cdn_update_does_not_send_empty_asset_version() {
        let mut login = login_response();
        login.cdn_version = 160;

        assert_eq!(
            check_nuverse_versions(&login, &version_info()),
            (true, false, true)
        );
    }

    #[test]
    fn nuverse_empty_fields_preserve_versions_but_allow_empty_asset_hash() {
        let mut existing = serde_json::json!({
            "appVersion": "6.0.2",
            "appHash": "app-hash",
            "dataVersion": "6.0.0.48",
            "assetVersion": "6.0.0.1",
            "assetHash": "stale-asset-hash",
            "cdnVersion": 159
        })
        .as_object()
        .unwrap()
        .clone();
        let incoming = login_response();
        let merged = merge_version_state(
            ServerRegion::Cn,
            true,
            &mut existing,
            &VersionInfo {
                app_version: String::new(),
                app_hash: String::new(),
                data_version: incoming.data_version,
                asset_version: incoming.asset_version,
                asset_hash: incoming.asset_hash,
                cdn_version: incoming.cdn_version,
            },
        );

        assert_eq!(merged.app_version, "6.0.0");
        assert_eq!(merged.app_hash, "app-hash");
        assert_eq!(merged.data_version, "6.0.0.48");
        assert_eq!(merged.asset_version, "6.0.0.1");
        assert_eq!(merged.asset_hash, "");
        assert_eq!(merged.cdn_version, 159);
        assert_eq!(existing["assetHash"], "");
    }

    #[test]
    fn cp_empty_asset_hash_preserves_existing_value() {
        let mut existing = serde_json::json!({"assetHash": "cp-asset-hash"})
            .as_object()
            .unwrap()
            .clone();
        let mut incoming = version_info();
        incoming.asset_hash.clear();

        let merged = merge_version_state(ServerRegion::Jp, false, &mut existing, &incoming);

        assert_eq!(merged.asset_hash, "cp-asset-hash");
    }

    #[test]
    fn validates_safe_components_and_merge_fallbacks() {
        assert!(is_safe_path_component("master_001"));
        for invalid in ["", ".", "..", "a/b", "a\\b", "a\0b"] {
            assert!(!is_safe_path_component(invalid));
        }

        let mut existing = serde_json::Map::new();
        existing.insert("appVersion".to_string(), JsonValue::String(String::new()));
        existing.insert("cdnVersion".to_string(), JsonValue::from(-1));
        let merged = merge_version_state(ServerRegion::Jp, false, &mut existing, &version_info());
        assert_eq!(merged.app_version, "6.0.2");
        assert_eq!(merged.cdn_version, 159);
        assert_eq!(
            non_empty_or_existing("new", &existing, "dataVersion"),
            "new"
        );
        assert_eq!(
            existing_or_non_empty(&existing, "missing", "fallback"),
            "fallback"
        );
    }

    #[tokio::test]
    async fn persisted_app_identity_follows_the_patch_pin() {
        let root = temp_dir();
        let path = root.join("version.json");
        let path = path.to_str().unwrap();
        std::fs::write(
            path,
            r#"{"appVersion":"6.4.0","appHash":"h","dataVersion":"1"}"#,
        )
        .unwrap();
        let app = AppIdentity {
            app_version: "6.4.1".to_string(),
            app_hash: "h".to_string(),
        };
        // Pinned (opt-in): 6.4.1 is stored as the 6.4.0 already there.
        assert!(!persist_app_identity(true, path, &app).await.unwrap());
        // Unpinned (the default): the patch release is kept, also through the
        // version merge.
        assert!(persist_app_identity(false, path, &app).await.unwrap());
        let merged = persist_version_file(ServerRegion::Cn, false, path, &version_info())
            .await
            .unwrap();
        assert_eq!(merged.app_version, "6.4.1");
        let merged = persist_version_file(ServerRegion::Cn, true, path, &version_info())
            .await
            .unwrap();
        assert_eq!(merged.app_version, "6.4.0");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn persists_versions_and_master_files_atomically() {
        let root = temp_dir();
        let updater = make_updater(ServerRegion::Jp, "http://127.0.0.1:1", &root, Vec::new()).await;
        let merged = updater
            .save_and_apply_version(&version_info())
            .await
            .unwrap();
        assert_eq!(merged.data_version, "6.0.0.48");
        assert!(root.join("6.0.0.48.json").exists());

        let master_dir = root.join("master");
        std::fs::create_dir_all(&master_dir).unwrap();
        let cryptor = crate::crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
        let cipher = root.join("payload.bin");
        std::fs::write(
            &cipher,
            cryptor
                .pack(&serde_json::json!({"cards": [{"id": 1}], "musics": []}))
                .unwrap(),
        )
        .unwrap();
        let tables = updater
            .decode_master_payload(&cipher, master_dir.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(tables.len(), 2);
        assert!(master_dir.join("cards.json").exists());
        assert!(master_dir.join("musics.json").exists());
        assert!(
            std::fs::read_dir(&root).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".msgpack")),
            "no plaintext twin is staged"
        );
        std::fs::write(
            &cipher,
            cryptor.pack(&serde_json::json!({"../escape": []})).unwrap(),
        )
        .unwrap();
        assert!(updater
            .decode_master_payload(&cipher, master_dir.to_str().unwrap())
            .await
            .is_err());
        assert!(!root.join("escape.json").exists());

        let mut no_split = login_response();
        no_split.data_version = "6.0.0.49".to_string();
        updater.update_master_data(None, &no_split).await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn computes_required_updates_and_publishes_version() {
        let root = temp_dir();
        let updater = make_updater(ServerRegion::Jp, "http://127.0.0.1:1", &root, Vec::new()).await;
        updater.client.refresh_version().await.unwrap();
        let mut login = login_response();
        login.data_version = "6.0.0.49".to_string();
        login.asset_version = "broken".to_string();
        login.asset_hash = "new-hash".to_string();
        assert_eq!(
            updater.required_updates(&login, &version_info()),
            (true, true, true)
        );
        updater.log_master_update(&login, false);
        updater.log_master_update(&login, true);
        updater
            .save_publish_and_notify(version_info(), &login, None, true)
            .await
            .unwrap();
        assert_eq!(updater.client.version_helper.get().data_version, "6.0.0.49");
        {
            let headers = updater.client.headers.lock();
            assert_eq!(headers["X-Data-Version"], login.data_version);
            assert_eq!(headers["X-Asset-Version"], login.asset_version);
        }
        updater.push_master_changes("6.0.0.49").await;
        updater.notify_sync_peers("6.0.0.49").await;
        updater.call_all_asset_updaters("asset", "hash", "").await;

        let nuverse = make_updater(ServerRegion::Cn, "http://127.0.0.1:1", &root, Vec::new()).await;
        assert_eq!(
            nuverse.required_updates(&login_response(), &version_info()),
            (false, false, false)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn calls_asset_updater_for_success_failure_and_network_error() {
        for status in [204, 500] {
            let (url, server) = spawn_server(Reply {
                status,
                content_type: "application/json",
                body: Vec::new(),
            })
            .await;
            let root = temp_dir();
            let updater = make_updater(
                ServerRegion::Jp,
                "http://127.0.0.1:1",
                &root,
                vec![AssetUpdaterInfo {
                    url,
                    authorization: "token".to_string(),
                    regions: Vec::new(),
                }],
            )
            .await;
            updater.call_all_asset_updaters("asset", "hash", "").await;
            server.abort();
            std::fs::remove_dir_all(root).unwrap();
        }

        let root = temp_dir();
        let updater = make_updater(
            ServerRegion::Jp,
            "http://127.0.0.1:1",
            &root,
            vec![AssetUpdaterInfo {
                url: "http://127.0.0.1:1".to_string(),
                authorization: String::new(),
                regions: Vec::new(),
            }],
        )
        .await;
        updater.call_all_asset_updaters("asset", "hash", "").await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn asset_updater_payload_carries_the_login_app_version() {
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let seen = bodies.clone();
        let app = Router::new().fallback(move |body: axum::body::Bytes| {
            let seen = seen.clone();
            async move {
                seen.lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap());
                axum::http::StatusCode::ACCEPTED
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = temp_dir();
        let updater = make_updater(
            ServerRegion::Cn,
            "http://127.0.0.1:1",
            &root,
            vec![AssetUpdaterInfo {
                url: format!("http://{address}/v2/assets/update"),
                authorization: String::new(),
                regions: Vec::new(),
            }],
        )
        .await;

        updater
            .call_all_asset_updaters("asset", "hash", "6.5.0")
            .await;
        updater.call_all_asset_updaters("asset", "hash", "").await;
        {
            let bodies = bodies.lock().unwrap();
            assert_eq!(bodies[0]["region"], "cn");
            assert_eq!(bodies[0]["app_version"], "6.5.0");
            assert!(
                bodies[1].get("app_version").is_none(),
                "an unknown version is left out, not sent empty"
            );
        }

        let remote = |app_version: &str| AppIdentity {
            app_version: app_version.to_string(),
            app_hash: "hash".to_string(),
        };
        assert_eq!(updater.login_app_version(Some(&remote(" 6.5.1 "))), "6.5.1");
        assert_eq!(updater.login_app_version(Some(&remote(""))), "");
        updater.client.version_helper.update(version_info());
        assert_eq!(updater.login_app_version(None), "6.0.2");
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn spawn_counting_server(
        status: u16,
        body: &'static str,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().fallback(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), hits, task)
    }

    #[test]
    fn asset_updater_regions_filter_and_deserialize() {
        let all: AssetUpdaterInfo = serde_yaml::from_str("url: http://a").unwrap();
        assert!(all.regions.is_empty());
        assert!(all.accepts(ServerRegion::Cn));
        let some: AssetUpdaterInfo =
            serde_yaml::from_str("url: http://a\nregions: [jp, en, cn]").unwrap();
        assert_eq!(
            some.regions,
            vec![ServerRegion::Jp, ServerRegion::En, ServerRegion::Cn]
        );
        assert!(some.accepts(ServerRegion::Cn));
        assert!(!some.accepts(ServerRegion::Tw));
        assert!(serde_yaml::from_str::<AssetUpdaterInfo>("url: x\nregions: [xx]").is_err());
    }

    #[test]
    fn matches_only_region_disabled_conflicts() {
        assert!(is_region_disabled_conflict(
            r#"{"error":"region `cn` is disabled"}"#
        ));
        assert!(is_region_disabled_conflict("Region `tw` Is Disabled"));
        assert!(!is_region_disabled_conflict(
            r#"{"error":"an update job is already running"}"#
        ));
        assert!(!is_region_disabled_conflict(""));
    }

    #[tokio::test]
    async fn skips_asset_updaters_for_other_regions_and_disabled_409() {
        let (jp_only, jp_hits, jp_task) = spawn_counting_server(204, "").await;
        let (disabled, disabled_hits, disabled_task) =
            spawn_counting_server(409, r#"{"error":"region `cn` is disabled"}"#).await;
        let (open, open_hits, open_task) = spawn_counting_server(200, "{}").await;
        let root = temp_dir();
        let updater = make_updater(
            ServerRegion::Cn,
            "http://127.0.0.1:1",
            &root,
            vec![
                AssetUpdaterInfo {
                    url: jp_only,
                    authorization: String::new(),
                    regions: vec![ServerRegion::Jp],
                },
                AssetUpdaterInfo {
                    url: disabled,
                    authorization: String::new(),
                    regions: Vec::new(),
                },
                AssetUpdaterInfo {
                    url: open,
                    authorization: String::new(),
                    regions: vec![ServerRegion::Cn, ServerRegion::Tw],
                },
            ],
        )
        .await;
        // A retried 409 would sleep 60 s; the timeout proves it was not retried.
        tokio::time::timeout(
            Duration::from_secs(10),
            updater.call_all_asset_updaters("asset", "hash", ""),
        )
        .await
        .expect("disabled-region 409 must not be retried");
        assert_eq!(jp_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(disabled_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(open_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        jp_task.abort();
        disabled_task.abort();
        open_task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn retries_busy_409() {
        let (busy, hits, task) =
            spawn_counting_server(409, r#"{"error":"job already running"}"#).await;
        let root = temp_dir();
        let updater = make_updater(
            ServerRegion::Jp,
            "http://127.0.0.1:1",
            &root,
            vec![AssetUpdaterInfo {
                url: busy,
                authorization: String::new(),
                regions: Vec::new(),
            }],
        )
        .await;
        // A busy 409 goes into the 60 s retry sleep, so the call must still be pending.
        assert!(tokio::time::timeout(
            Duration::from_secs(2),
            updater.call_all_asset_updaters("asset", "hash", ""),
        )
        .await
        .is_err());
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn remote_source_probes_and_fetches_streams() {
        let probe = LoginProbeResponse {
            ok: true,
            kind: None,
            message: None,
            data_version: "data".to_string(),
            asset_version: "asset".to_string(),
            asset_hash: "hash".to_string(),
            cdn_version: 7,
            suite_master_split_path: vec!["split".to_string()],
            app_version: String::new(),
            app_hash: String::new(),
        };
        let (url, server) = spawn_server(Reply {
            status: 200,
            content_type: "application/json",
            body: serde_json::to_vec(&probe).unwrap(),
        })
        .await;
        let source = RemoteMasterSource::new(
            ServerRegion::Jp,
            &MasterRemoteSourceConfig {
                url,
                token: "token".to_string(),
            },
            crate::upstream::build_internal_http_client().unwrap(),
        );
        let probed = source.probe().await.unwrap();
        assert_eq!(probed.login.data_version, "data");
        assert_eq!(probed.app, AppIdentity::default());
        server.abort();

        let (url, server) = spawn_server(Reply {
            status: 200,
            content_type: "application/octet-stream",
            body: vec![1, 2, 3],
        })
        .await;
        let source = RemoteMasterSource::new(
            ServerRegion::Jp,
            &MasterRemoteSourceConfig {
                url,
                token: String::new(),
            },
            crate::upstream::build_internal_http_client().unwrap(),
        );
        let dest = std::env::temp_dir().join(format!("haruki_split_{}", uuid::Uuid::new_v4()));
        assert_eq!(
            source.fetch_split_to_file("/split", &dest).await.unwrap(),
            3
        );
        assert_eq!(std::fs::read(&dest).unwrap(), vec![1, 2, 3]);
        server.abort();

        let envelope = InternalApiResponse {
            ok: false,
            status: Some(403),
            data: None,
            kind: Some("session_error".to_string()),
            message: Some("expired".to_string()),
        };
        let (url, server) = spawn_server(Reply {
            status: 200,
            content_type: "application/json",
            body: serde_json::to_vec(&envelope).unwrap(),
        })
        .await;
        let source = RemoteMasterSource::new(
            ServerRegion::Jp,
            &MasterRemoteSourceConfig {
                url,
                token: String::new(),
            },
            crate::upstream::build_internal_http_client().unwrap(),
        );
        assert!(matches!(
            source.fetch_split_to_file("/split", &dest).await,
            Err(AppError::SessionError)
        ));
        server.abort();

        let (url, server) = spawn_server(Reply {
            status: 500,
            content_type: "text/plain",
            body: Vec::new(),
        })
        .await;
        let source = RemoteMasterSource::new(
            ServerRegion::Jp,
            &MasterRemoteSourceConfig {
                url,
                token: String::new(),
            },
            crate::upstream::build_internal_http_client().unwrap(),
        );
        assert!(matches!(
            source.fetch_split_to_file("/split", &dest).await,
            Err(AppError::NetworkError(_))
        ));
        server.abort();
        let _ = std::fs::remove_file(&dest);
    }

    /// How a game-stream relay answer is read: a JSON content type (any
    /// parameters) is an error envelope; otherwise the bytes are the game's
    /// body and `x-haruki-game-status` says what the game answered (absent or
    /// unparsable = 200, from relays older than the header).
    #[tokio::test]
    async fn game_stream_reply_is_classified_by_content_type_and_game_status() {
        use axum::http::HeaderValue;
        let envelope = serde_json::to_vec(&InternalApiResponse {
            ok: false,
            status: None,
            data: None,
            kind: Some("upgrade_required".to_string()),
            message: Some("Upgrade required".to_string()),
        })
        .unwrap();
        // (content type, x-haruki-game-status, body, bytes written or error)
        type Case = (
            &'static str,
            Option<&'static str>,
            Vec<u8>,
            Result<u64, &'static str>,
        );
        let cases: Vec<Case> = vec![
            ("application/octet-stream", Some("200"), vec![9, 9], Ok(2)),
            ("application/octet-stream", None, vec![1, 2, 3], Ok(3)),
            ("application/octet-stream", Some("garbage"), vec![7], Ok(1)),
            (
                "application/octet-stream",
                Some("403"),
                vec![1],
                Err("unknown:403"),
            ),
            (
                "application/octet-stream",
                Some("426"),
                vec![1],
                Err("unknown:426"),
            ),
            (
                "application/json",
                None,
                envelope.clone(),
                Err("upgrade_required"),
            ),
            (
                "application/json; charset=utf-8",
                Some("200"),
                envelope.clone(),
                Err("upgrade_required"),
            ),
        ];
        for (content_type, game_status, body, expected) in cases {
            let app = Router::new().fallback(move || {
                let body = body.clone();
                async move {
                    let mut response = Response::new(Body::from(body));
                    let headers = response.headers_mut();
                    headers.insert("content-type", HeaderValue::from_static(content_type));
                    if let Some(status) = game_status {
                        headers.insert("x-haruki-game-status", HeaderValue::from_static(status));
                    }
                    response
                }
            });
            let url = crate::test_support::serve(app).await;
            let source = RemoteMasterSource::new(
                ServerRegion::Jp,
                &MasterRemoteSourceConfig {
                    url,
                    token: String::new(),
                },
                crate::upstream::build_internal_http_client().unwrap(),
            );
            let dest = std::env::temp_dir().join(format!("haruki_split_{}", uuid::Uuid::new_v4()));
            let outcome = source.fetch_split_to_file("/split", &dest).await;
            let label = format!("{content_type} {game_status:?}");
            match (outcome, expected) {
                (Ok(bytes), Ok(expected)) => assert_eq!(bytes, expected, "{label}"),
                (Err(AppError::Unknown { status, .. }), Err(expected)) => {
                    assert_eq!(format!("unknown:{status}"), expected, "{label}");
                    assert!(!dest.exists(), "{label}: a non-200 body is never written");
                }
                (Err(e), Err(expected)) => assert_eq!(e.kind(), expected, "{label}"),
                (outcome, expected) => panic!("{label}: {outcome:?} vs {expected:?}"),
            }
            let _ = std::fs::remove_file(&dest);
        }
    }

    /// One master payload is decoded at a time per process: a decode waits
    /// for the single `DECODE_GATE` permit, so the peaks of several regions'
    /// decodes never stack.
    #[tokio::test]
    async fn master_decodes_wait_for_the_single_decode_permit() {
        let root = temp_dir();
        let updater =
            Arc::new(make_updater(ServerRegion::Jp, "http://127.0.0.1:1", &root, vec![]).await);
        let cipher = root.join("payload.bin");
        std::fs::write(
            &cipher,
            crate::crypto::SekaiCryptor::from_hex(KEY, IV)
                .unwrap()
                .pack(&serde_json::json!({"cards": [{"id": 1}]}))
                .unwrap(),
        )
        .unwrap();
        let master_dir = root.join("master").to_string_lossy().into_owned();
        std::fs::create_dir_all(&master_dir).unwrap();
        // Held here (waiting out any other test's decode first).
        let permit = DECODE_GATE.acquire().await.unwrap();
        assert!(
            DECODE_GATE.try_acquire().is_err(),
            "the gate has one permit"
        );
        let task = {
            let (updater, cipher, master_dir) =
                (updater.clone(), cipher.clone(), master_dir.clone());
            tokio::spawn(async move { updater.decode_master_payload(&cipher, &master_dir).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !task.is_finished(),
            "a decode started while another held the gate"
        );
        assert!(!root.join("master/cards.json").exists());
        drop(permit);
        let produced = task.await.unwrap().unwrap();
        assert!(produced.contains("cards.json"));
        assert!(root.join("master/cards.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn restores_master_with_separate_cipher_and_rejects_partial_override() {
        let root = temp_dir();
        let mut updater =
            make_updater(ServerRegion::Tw, "http://127.0.0.1:1", &root, Vec::new()).await;
        let client = Arc::get_mut(&mut updater.client).unwrap();
        client.config.master_aes_key_hex = IV.to_string();
        client.config.master_aes_iv_hex = KEY.to_string();
        let master_cipher = crate::crypto::SekaiCryptor::from_hex(IV, KEY).unwrap();
        let body = master_cipher
            .pack(&serde_json::json!({"cards": [{"id": 640}]}))
            .unwrap();
        assert!(client.cryptor.unpack::<serde_json::Value>(&body).is_err());
        let cipher = root.join("master.bin");
        std::fs::write(&cipher, body).unwrap();
        let master = root.join("master");
        std::fs::create_dir_all(&master).unwrap();
        updater
            .decode_master_payload(&cipher, master.to_str().unwrap())
            .await
            .unwrap();
        let cards: serde_json::Value =
            serde_json::from_slice(&std::fs::read(master.join("cards.json")).unwrap()).unwrap();
        assert_eq!(cards[0]["id"], 640);
        Arc::get_mut(&mut updater.client)
            .unwrap()
            .config
            .master_aes_iv_hex
            .clear();
        assert!(matches!(
            updater
                .decode_master_payload(&cipher, master.to_str().unwrap())
                .await,
            Err(AppError::CryptoError(_))
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn downloads_and_restores_nuverse_master() {
        let cryptor = crate::crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
        let body = cryptor
            .pack(&serde_json::json!({"cards": [{"id": 1}]}))
            .unwrap();
        let (url, server) = spawn_server(Reply {
            status: 200,
            content_type: "application/octet-stream",
            body,
        })
        .await;
        let root = temp_dir();
        let updater = make_updater(ServerRegion::Cn, &url, &root, Vec::new()).await;
        let cipher = root.join("nuverse.bin");
        let len = updater
            .download_nuverse_master(&url, &cipher)
            .await
            .unwrap();
        assert_eq!(
            len as usize,
            std::fs::metadata(&cipher).unwrap().len() as usize
        );
        let master_dir = root.join("master");
        std::fs::create_dir_all(&master_dir).unwrap();
        updater
            .decode_master_payload(&cipher, master_dir.to_str().unwrap())
            .await
            .unwrap();
        let cards: serde_json::Value =
            sonic_rs::from_slice(&std::fs::read(master_dir.join("cards.json")).unwrap()).unwrap();
        assert_eq!(cards[0]["id"], 1);
        std::fs::remove_file(master_dir.join("cards.json")).unwrap();
        let mut login = login_response();
        login.cdn_version = 1;
        updater.update_master_data(None, &login).await.unwrap();
        assert!(root.join("master/cards.json").exists());
        server.abort();
        // A failing download surfaces the last transport error.
        let dead = make_updater(ServerRegion::Cn, "http://127.0.0.1:1", &root, Vec::new()).await;
        assert!(dead
            .download_nuverse_master("http://127.0.0.1:1/x", &cipher)
            .await
            .is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn downloads_cp_splits_locally_and_through_remote_source() {
        let cryptor = crate::crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
        let encrypted = cryptor
            .pack(&serde_json::json!({"events": [{"id": 1}]}))
            .unwrap();
        let (url, server) = spawn_server(Reply {
            status: 200,
            content_type: "application/octet-stream",
            body: encrypted.clone(),
        })
        .await;
        let root = temp_dir();
        let updater = make_updater(ServerRegion::Jp, &url, &root, Vec::new()).await;
        let session = AccountSession::new(crate::client::AccountType::CP(
            crate::client::SekaiAccountCP {
                user_id: "1".to_string(),
                device_id: "device".to_string(),
                credential: "credential".to_string(),
            },
        ));
        let cipher = root.join("split.bin");
        updater
            .download_cp_master_split(&session, "/split", &cipher)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&cipher).unwrap(), encrypted);
        let mut login = login_response();
        login.suite_master_split_path = vec!["split".to_string(), "/split".to_string()];
        std::fs::create_dir_all(root.join("master")).unwrap();
        updater
            .download_master_files(
                Some(&session),
                &login,
                root.join("master").to_str().unwrap(),
            )
            .await
            .unwrap();
        assert!(root.join("master/events.json").exists());
        server.abort();

        let (url, server) = spawn_server(Reply {
            status: 200,
            content_type: "application/octet-stream",
            body: encrypted.clone(),
        })
        .await;
        let remote = RemoteMasterSource::new(
            ServerRegion::Jp,
            &MasterRemoteSourceConfig {
                url,
                token: String::new(),
            },
            crate::upstream::build_internal_http_client().unwrap(),
        );
        updater
            .download_cp_master_split_remote(&remote, "/split", &cipher)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&cipher).unwrap(), encrypted);
        let master_dir = root.join("master");
        std::fs::remove_file(master_dir.join("events.json")).unwrap();
        updater
            .decode_master_payload(&cipher, master_dir.to_str().unwrap())
            .await
            .unwrap();
        let events: serde_json::Value =
            sonic_rs::from_slice(&std::fs::read(master_dir.join("events.json")).unwrap()).unwrap();
        assert_eq!(events[0]["id"], 1);
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn path_handler(
        State(bodies): State<Arc<std::collections::HashMap<String, Vec<u8>>>>,
        uri: axum::http::Uri,
    ) -> Response<Body> {
        let split = uri.path().rsplit('/').next().unwrap_or_default();
        let body = bodies.get(split).cloned().unwrap_or_default();
        Response::builder()
            .header("content-type", "application/octet-stream")
            .body(Body::from(body))
            .unwrap()
    }

    #[tokio::test]
    async fn prunes_stale_files_only_after_a_complete_dump() {
        let cryptor = crate::crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
        let bodies: std::collections::HashMap<String, Vec<u8>> = [
            (
                "a".to_string(),
                cryptor
                    .pack(&serde_json::json!({"a": [{"id": 1}], "b": []}))
                    .unwrap(),
            ),
            (
                "b".to_string(),
                cryptor
                    .pack(&serde_json::json!({"c": [], "d": {"k": 1}}))
                    .unwrap(),
            ),
            ("bad".to_string(), b"not a master payload".to_vec()),
        ]
        .into_iter()
        .collect();
        let app = Router::new()
            .fallback(path_handler)
            .with_state(Arc::new(bodies));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = temp_dir();
        let updater = make_updater(ServerRegion::Jp, &url, &root, Vec::new()).await;
        let session = AccountSession::new(crate::client::AccountType::CP(
            crate::client::SekaiAccountCP {
                user_id: "1".to_string(),
                device_id: "device".to_string(),
                credential: "credential".to_string(),
            },
        ));
        let master = root.join("master");
        std::fs::create_dir_all(&master).unwrap();
        std::fs::write(master.join("dropped.json"), "[]").unwrap();
        std::fs::write(master.join("notes.txt"), "keep").unwrap();
        let login = |splits: &[&str]| {
            let mut login = login_response();
            login.suite_master_split_path = splits.iter().map(|s| s.to_string()).collect();
            login
        };

        // A failed split aborts the update before any pruning (or pending).
        assert!(updater
            .update_master_data(Some(&session), &login(&["/a", "/bad"]))
            .await
            .is_err());
        assert!(!root.join("prune-pending.json").exists());

        // First complete dump over two splits: the union is kept and the
        // missing table only becomes pending.
        updater
            .update_master_data(Some(&session), &login(&["/a", "b"]))
            .await
            .unwrap();
        assert!(master.join("dropped.json").exists());
        assert!(root.join("prune-pending.json").exists());
        // Missing again from the next complete dump: deleted.
        updater
            .update_master_data(Some(&session), &login(&["/a", "b"]))
            .await
            .unwrap();
        for name in ["a.json", "b.json", "c.json", "d.json", "notes.txt"] {
            assert!(master.join(name).exists(), "{name} kept");
        }
        assert!(!master.join("dropped.json").exists());
        std::fs::write(master.join("dropped.json"), "[]").unwrap();

        // A dump far smaller than the directory trips the guard: the update
        // succeeds but nothing is deleted.
        updater
            .update_master_data(Some(&session), &login(&["/a"]))
            .await
            .unwrap();
        for name in ["a.json", "b.json", "c.json", "d.json", "dropped.json"] {
            assert!(master.join(name).exists(), "{name} kept by the guard");
        }
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn notifies_successful_and_failing_sync_peers() {
        for status in [200, 500] {
            let (url, server) = spawn_server(Reply {
                status,
                content_type: "application/json",
                body: Vec::new(),
            })
            .await;
            let root = temp_dir();
            let mut updater =
                make_updater(ServerRegion::Jp, "http://127.0.0.1:1", &root, Vec::new()).await;
            Arc::get_mut(&mut updater.client)
                .unwrap()
                .config
                .master_sync
                .notify
                .push(crate::config::MasterSyncPeer {
                    url,
                    token: "secret".to_string(),
                });
            updater.notify_sync_peers("data").await;
            server.abort();
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn remote_source_reports_bad_status_and_error_probe() {
        for (status, body) in [
            (500, Vec::new()),
            (
                200,
                serde_json::to_vec(&LoginProbeResponse {
                    ok: false,
                    kind: Some("no_account".to_string()),
                    message: Some("none".to_string()),
                    data_version: String::new(),
                    asset_version: String::new(),
                    asset_hash: String::new(),
                    cdn_version: 0,
                    suite_master_split_path: Vec::new(),
                    app_version: String::new(),
                    app_hash: String::new(),
                })
                .unwrap(),
            ),
        ] {
            let (url, server) = spawn_server(Reply {
                status,
                content_type: "application/json",
                body,
            })
            .await;
            let source = RemoteMasterSource::new(
                ServerRegion::Jp,
                &MasterRemoteSourceConfig {
                    url,
                    token: String::new(),
                },
                crate::upstream::build_internal_http_client().unwrap(),
            );
            assert!(source.probe().await.is_err());
            server.abort();
        }
    }

    #[tokio::test]
    async fn check_update_runs_complete_remote_nuverse_pipeline() {
        use crate::telemetry::{names, testing};
        let capture = testing::capture();
        // The local version file says 6.0.2 / app-hash (`version_info`).
        for (remote_version, expected_version, expected_hash) in [
            // A newer account node identity is adopted.
            ("6.1.0", "6.1.0", "remote-app-hash"),
            // A stale account node (not pushed to yet) never rolls back.
            ("6.0.1", "6.0.2", "app-hash"),
            // The same version with another hash is the account node's.
            ("6.0.2", "6.0.2", "remote-app-hash"),
        ] {
            let cryptor = crate::crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
            let probe = LoginProbeResponse {
                ok: true,
                kind: None,
                message: None,
                data_version: "6.0.0.49".to_string(),
                asset_version: "6.0.0.2".to_string(),
                asset_hash: "new-asset".to_string(),
                cdn_version: 160,
                suite_master_split_path: Vec::new(),
                app_version: remote_version.to_string(),
                app_hash: "remote-app-hash".to_string(),
            };
            let (url, server) = spawn_update_server(UpdateReply {
                probe: serde_json::to_vec(&probe).unwrap(),
                master: cryptor
                    .pack(&serde_json::json!({"cards": [{"id": 1}]}))
                    .unwrap(),
            })
            .await;
            let root = temp_dir();
            let mut updater = make_updater(ServerRegion::Cn, &url, &root, Vec::new()).await;
            updater.client.refresh_version().await.unwrap();
            updater.remote_source = Some(RemoteMasterSource::new(
                ServerRegion::Cn,
                &MasterRemoteSourceConfig {
                    url,
                    token: "token".to_string(),
                },
                crate::upstream::build_internal_http_client().unwrap(),
            ));
            updater.check_update().await;
            assert!(root.join("master/cards.json").exists());
            let cn = ("region", "cn");
            assert_eq!(
                capture.gauge(names::MASTER_LAST_RESULT, &[cn, ("result", "ok")]),
                Some(1.0)
            );
            assert_eq!(
                capture.gauge(
                    names::MASTER_DATA_VERSION,
                    &[cn, ("data_version", "6.0.0.49")]
                ),
                Some(1.0)
            );
            assert!(capture.counter(names::MASTER_DOWNLOAD_BYTES, &[cn]) > 0);
            let persisted: VersionInfo =
                sonic_rs::from_slice(&std::fs::read(root.join("version.json")).unwrap()).unwrap();
            assert_eq!(persisted.data_version, "6.0.0.49");
            assert_eq!(persisted.cdn_version, 160);
            assert_eq!(persisted.app_version, expected_version, "{remote_version}");
            assert_eq!(persisted.app_hash, expected_hash, "{remote_version}");
            // The running client logs in with what the file now says.
            let headers = updater.client.headers.lock().clone();
            assert_eq!(headers["X-App-Version"], expected_version);
            assert_eq!(headers["X-App-Hash"], expected_hash);
            assert_eq!(
                updater.client.version_helper.get().app_version,
                expected_version
            );
            server.abort();
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn version_backoff_doubles_to_a_cap_and_resets_on_success_or_a_new_version() {
        let key = |data: &str| VersionKey {
            data_version: data.to_string(),
            asset_version: "6.0.0.2".to_string(),
            asset_hash: String::new(),
            cdn_version: 160,
        };
        let t0 = std::time::Instant::now();
        let secs = |s: u64| Duration::from_secs(s);
        let mut backoff = VersionBackoff::default();
        assert!(backoff.holds(&key("1"), t0).is_none());
        let waits: Vec<u64> = (0..8)
            .map(|_| backoff.failed(&key("1"), t0).as_secs() / 60)
            .collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30, 30]);

        let mut backoff = VersionBackoff::default();
        assert_eq!(backoff.failed(&key("1"), t0), secs(60));
        assert_eq!(backoff.holds(&key("1"), t0 + secs(10)), Some((1, secs(50))));
        // The next minute's tick runs it, even when it fires a little early.
        assert!(backoff.holds(&key("1"), t0 + secs(57)).is_none());
        assert_eq!(backoff.failed(&key("1"), t0), secs(120));
        // Another version is produced at once and starts its own count.
        assert!(backoff.holds(&key("2"), t0 + secs(1)).is_none());
        assert_eq!(backoff.failed(&key("1"), t0), secs(60));
        backoff.succeeded();
        assert!(backoff.holds(&key("1"), t0 + secs(1)).is_none());
        assert_eq!(backoff.failed(&key("1"), t0), secs(60));
    }

    /// A version whose payload does not decode is downloaded once per
    /// backoff step, not on every minute's check; the check itself (the
    /// login probe) still runs every time.
    #[tokio::test]
    async fn a_failing_version_is_held_back_between_attempts() {
        use crate::telemetry::{names, testing};
        let capture = testing::capture();
        let probe = LoginProbeResponse {
            ok: true,
            kind: None,
            message: None,
            data_version: "6.0.0.49".to_string(),
            asset_version: "6.0.0.2".to_string(),
            asset_hash: "new-asset".to_string(),
            cdn_version: 160,
            suite_master_split_path: Vec::new(),
            app_version: String::new(),
            app_hash: String::new(),
        };
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let downloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = Router::new().fallback({
            let probes = probes.clone();
            let downloads = downloads.clone();
            let probe = serde_json::to_vec(&probe).unwrap();
            move |uri: axum::http::Uri| {
                let probes = probes.clone();
                let downloads = downloads.clone();
                let probe = probe.clone();
                async move {
                    let counter = if uri.path().ends_with("/internal/login-probe") {
                        &probes
                    } else {
                        &downloads
                    };
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let (content_type, body) = if uri.path().ends_with("/internal/login-probe") {
                        ("application/json", probe)
                    } else {
                        ("application/octet-stream", b"not a master payload".to_vec())
                    };
                    Response::builder()
                        .header("content-type", content_type)
                        .body(Body::from(body))
                        .unwrap()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = temp_dir();
        let mut updater = make_updater(ServerRegion::Cn, &url, &root, Vec::new()).await;
        updater.remote_source = Some(RemoteMasterSource::new(
            ServerRegion::Cn,
            &MasterRemoteSourceConfig {
                url,
                token: "token".to_string(),
            },
            crate::upstream::build_internal_http_client().unwrap(),
        ));
        let count =
            |c: &std::sync::atomic::AtomicUsize| c.load(std::sync::atomic::Ordering::SeqCst);
        let cn = ("region", "cn");
        let last =
            |result: &str| capture.gauge(names::MASTER_LAST_RESULT, &[cn, ("result", result)]);

        updater.check_update().await;
        assert_eq!((count(&probes), count(&downloads)), (1, 1));
        assert_eq!(last("failed"), Some(1.0));
        for _ in 0..3 {
            updater.check_update().await;
        }
        assert_eq!((count(&probes), count(&downloads)), (4, 1));
        assert_eq!(last("backoff"), Some(1.0));
        assert_eq!(
            capture.counter(names::MASTER_RUNS, &[cn, ("result", "backoff")]),
            3
        );
        // Due again: one more attempt, then held back for twice as long.
        updater.backoff.lock().expire();
        updater.check_update().await;
        assert_eq!((count(&probes), count(&downloads)), (5, 2));
        assert_eq!(updater.backoff.lock().state.as_ref().unwrap().failures, 2);
        updater.check_update().await;
        assert_eq!(count(&downloads), 2);
        let persisted: VersionInfo =
            sonic_rs::from_slice(&std::fs::read(root.join("version.json")).unwrap()).unwrap();
        assert_eq!(persisted.data_version, "6.0.0.48", "nothing was saved");
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn peer_app_identity_is_adopted_forward_only() {
        let id = |version: &str, hash: &str| AppIdentity {
            app_version: version.to_string(),
            app_hash: hash.to_string(),
        };
        let local = id("6.5.0", "h");
        let cases = [
            (id("6.6.0", "h2"), AdoptDecision::Adopt),
            (id("6.5.0.1", "h2"), AdoptDecision::Adopt),
            (id("6.10.0", "h"), AdoptDecision::Adopt),
            (id("6.5.0", "h2"), AdoptDecision::Adopt),
            (id(" 6.5.0 ", "h"), AdoptDecision::Unchanged),
            (id("6.5", "h"), AdoptDecision::Unchanged),
            (id("6.5.0", ""), AdoptDecision::Unchanged),
            (id("", ""), AdoptDecision::Unchanged),
            (id("6.4.9", "h2"), AdoptDecision::Older),
            (id("6.4.99.9", "h"), AdoptDecision::Older),
            (id("6.6.x", "h2"), AdoptDecision::Incomparable),
            (id("", "h2"), AdoptDecision::Incomparable),
        ];
        for (incoming, expected) in cases {
            assert_eq!(adopt_decision(&local, &incoming), expected, "{incoming:?}");
        }
        // Nothing recorded locally: anything fills the gap.
        assert_eq!(
            adopt_decision(&id("", ""), &id("6.0.0", "h")),
            AdoptDecision::Adopt
        );
        assert_eq!(
            adopt_decision(&id("6.0.0", ""), &id("", "h")),
            AdoptDecision::Adopt
        );
        assert_eq!(
            adopt_decision(&id("bad", "h"), &id("6.0.0", "h")),
            AdoptDecision::Incomparable
        );
    }

    #[tokio::test]
    async fn adopting_a_peer_identity_never_downgrades_the_file() {
        let root = temp_dir();
        let path = root.join("version.json");
        let path = path.to_str().unwrap();
        std::fs::write(
            path,
            r#"{"appVersion":"6.5.0","appHash":"h","dataVersion":"1","assetVersion":"1"}"#,
        )
        .unwrap();
        let read =
            || -> VersionInfo { sonic_rs::from_slice(&std::fs::read(path).unwrap()).unwrap() };
        let app = |version: &str, hash: &str| AppIdentity {
            app_version: version.to_string(),
            app_hash: hash.to_string(),
        };
        let adopt = |incoming: AppIdentity| async move {
            adopt_peer_app_identity(ServerRegion::Tw, false, path, &incoming, "owner")
                .await
                .unwrap()
        };
        assert!(!adopt(app("6.4.0", "old")).await);
        assert_eq!(read().app_version, "6.5.0");
        assert_eq!(read().app_hash, "h");
        assert!(adopt(app("6.6.0", "new")).await);
        assert_eq!(read().app_version, "6.6.0");
        assert_eq!(read().app_hash, "new");
        assert!(!adopt(app("6.6.0", "new")).await);
        assert_eq!(read().data_version, "1");
        // The patch pin applies before the comparison: 6.6.3 pins to 6.6.0.
        assert!(!adopt_peer_app_identity(
            ServerRegion::Tw,
            true,
            path,
            &app("6.6.3", "new"),
            "owner"
        )
        .await
        .unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn version_merge_keeps_the_on_disk_app_identity() {
        // A master update or sync never moves appVersion/appHash: they belong
        // to the app-identity push (unless the file has none yet).
        let mut existing = serde_json::json!({
            "appVersion": "6.5.0",
            "appHash": "pushed-hash",
            "dataVersion": "6.5.0.1",
        })
        .as_object()
        .unwrap()
        .clone();
        let incoming = VersionInfo {
            app_version: "6.5.2".to_string(),
            app_hash: "other-hash".to_string(),
            data_version: "6.5.0.2".to_string(),
            ..version_info()
        };
        let merged = merge_version_state(ServerRegion::Tw, false, &mut existing, &incoming);
        assert_eq!(merged.app_version, "6.5.0");
        assert_eq!(merged.app_hash, "pushed-hash");
        assert_eq!(merged.data_version, "6.5.0.2");
        assert_eq!(existing["appVersion"], "6.5.0");
        assert_eq!(existing["appHash"], "pushed-hash");
    }

    #[tokio::test]
    async fn check_update_returns_cleanly_without_session_or_version_file() {
        let root = temp_dir();
        let capture = crate::telemetry::testing::capture();
        let updater = make_updater(ServerRegion::Jp, "http://127.0.0.1:1", &root, Vec::new()).await;
        updater.check_update().await;
        std::fs::remove_file(&updater.client.config.version_path).unwrap();
        updater.check_update().await;
        let jp = ("region", "jp");
        assert_eq!(
            capture.counter(
                crate::telemetry::names::MASTER_RUNS,
                &[jp, ("result", "failed")]
            ),
            2
        );
        assert!(capture
            .gauge(crate::telemetry::names::MASTER_LAST_RUN, &[jp])
            .is_some());
        std::fs::remove_dir_all(root).unwrap();
    }
}
