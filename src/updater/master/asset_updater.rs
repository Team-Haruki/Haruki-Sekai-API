//! Asset-updater notification: on an asset version change the producer
//! tells every `asset_updater_servers` entry that accepts the region.
//!
//! The calls run in the background ([`AssetUpdaterNotifier::notify`]), so a
//! slow or busy updater (a 409 "job running" is retried every 60 s, up to
//! ten times) never holds back the master download and publish. A call for
//! the asset version already being notified is not started twice; a newer
//! one replaces the calls of the older.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::{AssetUpdaterInfo, ServerRegion};

const ASSET_UPDATER_CONFLICT_RETRY_DELAY_SECS: u64 = 60;
const ASSET_UPDATER_MAX_CONFLICT_RETRIES: u8 = 10;

/// The asset updater answers 409 both for "a job is already running" (worth
/// retrying) and for "region `xx` is disabled" on a node that does not own the
/// region (never going to succeed). Only the latter is matched here.
pub(super) fn is_region_disabled_conflict(body: &str) -> bool {
    body.to_ascii_lowercase().contains("is disabled")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AssetUpdaterPayload {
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

impl AssetUpdaterPayload {
    pub(super) fn new(
        region: ServerRegion,
        asset_version: &str,
        asset_hash: &str,
        app_version: &str,
    ) -> Self {
        Self {
            region: region.as_str().to_string(),
            asset_version: asset_version.to_string(),
            asset_hash: asset_hash.to_string(),
            dry_run: false,
            app_version: app_version.to_string(),
        }
    }
}

/// The calls currently running in the background, and what they announce.
struct Running {
    payload: AssetUpdaterPayload,
    task: tokio::task::JoinHandle<()>,
}

/// The asset updaters of one region's producer.
pub(super) struct AssetUpdaterNotifier {
    region: ServerRegion,
    servers: Vec<AssetUpdaterInfo>,
    http: reqwest::Client,
    running: parking_lot::Mutex<Option<Running>>,
    /// The wait before a busy 409 is retried
    /// (`ASSET_UPDATER_CONFLICT_RETRY_DELAY_SECS`).
    conflict_retry_delay: Duration,
}

impl AssetUpdaterNotifier {
    pub(super) fn new(
        region: ServerRegion,
        servers: Vec<AssetUpdaterInfo>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            region,
            servers,
            http,
            running: parking_lot::Mutex::new(None),
            conflict_retry_delay: Duration::from_secs(ASSET_UPDATER_CONFLICT_RETRY_DELAY_SECS),
        }
    }

    /// The same notifier with busy 409s retried after `delay`.
    #[cfg(test)]
    pub(super) fn with_conflict_retry_delay(mut self, delay: Duration) -> Self {
        self.conflict_retry_delay = delay;
        self
    }

    fn targets(&self) -> Vec<&AssetUpdaterInfo> {
        self.servers
            .iter()
            .filter(|info| info.accepts(self.region))
            .collect()
    }

    /// Start the calls for `payload` in the background and return at once.
    /// Calls for the same payload still running are left to finish (nothing
    /// new is started); calls for another payload are stopped first, since
    /// a newer asset version supersedes them.
    pub(super) fn notify(self: &Arc<Self>, payload: AssetUpdaterPayload) {
        if self.targets().is_empty() {
            return;
        }
        let region = self.region.as_str().to_uppercase();
        let mut running = self.running.lock();
        if let Some(previous) = running.as_ref().filter(|r| !r.task.is_finished()) {
            if previous.payload == payload {
                info!(
                    "{} Asset updater calls for assetVersion {} are still running; not starting them again",
                    region, payload.asset_version
                );
                crate::telemetry::asset_updater_call(self.region, "already_running");
                return;
            }
            info!(
                "{} Asset updater calls for assetVersion {} superseded by {}",
                region, previous.payload.asset_version, payload.asset_version
            );
            previous.task.abort();
            crate::telemetry::asset_updater_call(self.region, "superseded");
        }
        let this = self.clone();
        let task_payload = payload.clone();
        let task = tokio::spawn(async move { this.call_all(&task_payload).await });
        *running = Some(Running { payload, task });
    }

    /// Call every accepting updater with `payload`, concurrently, until each
    /// has answered (409 retries included).
    pub(super) async fn call_all(&self, payload: &AssetUpdaterPayload) {
        let targets = self.targets();
        if targets.is_empty() {
            return;
        }
        info!(
            "{} Calling {} of {} asset updater server(s)...",
            self.region.as_str().to_uppercase(),
            targets.len(),
            self.servers.len()
        );
        let futures: Vec<_> = targets
            .into_iter()
            .map(|info| self.call(info, payload))
            .collect();
        futures::future::join_all(futures).await;
        info!(
            "{} Asset updater calls complete",
            self.region.as_str().to_uppercase()
        );
    }

    async fn call(&self, info: &AssetUpdaterInfo, payload: &AssetUpdaterPayload) {
        let outcome = self.call_outcome(info, payload).await;
        crate::telemetry::asset_updater_call(self.region, outcome);
    }

    /// One updater, 409 retries included. Returns the outcome for the
    /// metrics: `ok`, `error_status`, `disabled`, `busy_gave_up`,
    /// `network_error`.
    async fn call_outcome(
        &self,
        info: &AssetUpdaterInfo,
        payload: &AssetUpdaterPayload,
    ) -> &'static str {
        let endpoint = &info.url;
        let region = self.region.as_str().to_uppercase();
        let mut conflict_retries = 0u8;
        loop {
            let mut req = self
                .http
                .post(endpoint)
                .header("Content-Type", "application/json")
                .header(
                    "User-Agent",
                    format!("Haruki-Sekai-API/{}", env!("CARGO_PKG_VERSION")),
                );
            if !info.authorization.is_empty() {
                req = req.header("Authorization", format!("Bearer {}", info.authorization));
            }
            let resp = match req.json(payload).send().await {
                Ok(resp) => resp,
                Err(e) => {
                    warn!(
                        "{} Asset updater call to {} failed: {}",
                        region, endpoint, e
                    );
                    return "network_error";
                }
            };
            if resp.status().as_u16() == 409 {
                let body = resp.text().await.unwrap_or_default();
                if is_region_disabled_conflict(&body) {
                    warn!(
                        "{} Asset updater {} does not accept this region (409: {}); skipping. \
                         Set `regions` on this asset_updater_servers entry to avoid the call",
                        region,
                        endpoint,
                        body.chars().take(200).collect::<String>()
                    );
                    return "disabled";
                }
                if conflict_retries >= ASSET_UPDATER_MAX_CONFLICT_RETRIES {
                    warn!(
                        "{} Asset updater call to {} kept returning 409; giving up after {} retries",
                        region, endpoint, ASSET_UPDATER_MAX_CONFLICT_RETRIES
                    );
                    return "busy_gave_up";
                }
                conflict_retries += 1;
                warn!(
                    "{} Asset updater call to {} returned 409; retry {}/{} in {}s",
                    region,
                    endpoint,
                    conflict_retries,
                    ASSET_UPDATER_MAX_CONFLICT_RETRIES,
                    self.conflict_retry_delay.as_secs()
                );
                tokio::time::sleep(self.conflict_retry_delay).await;
                continue;
            }
            if !resp.status().is_success() {
                warn!(
                    "{} Asset updater call to {} returned status {}",
                    region,
                    endpoint,
                    resp.status()
                );
                return "error_status";
            }
            return "ok";
        }
    }

    /// Whether background calls are still running.
    #[cfg(test)]
    pub(super) fn is_running(&self) -> bool {
        self.running
            .lock()
            .as_ref()
            .is_some_and(|r| !r.task.is_finished())
    }
}
