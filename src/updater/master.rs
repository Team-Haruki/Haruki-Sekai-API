//! The master producer of one region: every cron tick it checks the game's
//! versions and, when there is something new, downloads and decodes the
//! master data and hands it to the publish pipeline (`updater::publish`).
//!
//! - `versions`: what a check calls for (master, assets, version file)
//! - `backoff`: per-version failure backoff
//! - `asset_updater`: the asset-updater notification (in the background)
//! - `download`: payload download and streaming decode (`DECODE_GATE`)
//! - `notify`: the `master-updated` webhook to pulling nodes
//! - `status`: the producer's observable state (`/health`, metrics)

use std::sync::Arc;
use std::time::Duration;

use tracing::{error, info, warn};

use super::git::GitHelper;
pub use super::master_source::{
    LocalAccounts, PayloadSource, RemoteMasterSource, RemoteProbe, SessionSplits, VersionCheck,
    VersionSource,
};
use super::prune::PrunePolicy;
use super::publish::{
    AdoptIdentity, MasterPublisher, Publication, PublishRole, PublishStage, PublishTarget,
    PublisherConfig, VersionUpdate,
};
use crate::client::helper::VersionInfo;
use crate::client::RegionContext;
use crate::config::{AssetUpdaterInfo, GitConfig, ServerRegion};
use crate::telemetry::MasterRunResult;

mod asset_updater;
mod backoff;
mod download;
mod notify;
mod status;
mod versions;

use asset_updater::{AssetUpdaterNotifier, AssetUpdaterPayload};
use backoff::{VersionBackoff, VersionKey};
pub(crate) use download::{
    CP_MASTER_SPLIT_MAX_RETRIES, CP_MASTER_SPLIT_RETRY_DELAY_SECS, MASTER_HEADER_TIMEOUT_SECS,
    MASTER_STALL_TIMEOUT_SECS, MASTER_TOTAL_TIMEOUT_SECS,
};
pub(crate) use notify::notify_sync_peers;
pub(crate) use status::CheckOutcome;
pub use status::{ProducerFailure, ProducerSnapshot, ProducerStatus, ProducerStatuses};
use versions::dump_version;

/// Defined in `sekai-core` (shared with the registry).
pub use sekai_core::version::AppIdentity;

/// Defined in `sekai-core` (shared with the registry).
pub(crate) use sekai_core::fs::is_safe_path_component;

pub struct MasterUpdater {
    pub region: ServerRegion,
    /// The region apart from its accounts: settings, cipher, schema, the
    /// CDN client, the version state.
    ctx: Arc<RegionContext>,
    /// Where the version check logs in: this node's accounts
    /// ([`LocalAccounts`]) or a peer's ([`RemoteMasterSource`]: login probe
    /// + relayed split bytes).
    versions: Box<dyn VersionSource>,
    /// `asset_updater_servers`, called in the background.
    asset_updaters: Arc<AssetUpdaterNotifier>,
    update_lock: tokio::sync::Mutex<()>,
    /// Everything after the download: prune, ingest, version, git, notify.
    publisher: MasterPublisher,
    /// Holds back a version whose production keeps failing.
    backoff: parking_lot::Mutex<VersionBackoff>,
    /// What the last checks did, for `/health`.
    status: Arc<ProducerStatus>,
}

impl MasterUpdater {
    /// The producer of `ctx`'s region, checking versions with `versions`.
    pub fn new(
        ctx: Arc<RegionContext>,
        versions: Box<dyn VersionSource>,
        git_config: Option<&GitConfig>,
        proxy: Option<String>,
        asset_updater_servers: Vec<AssetUpdaterInfo>,
        db: Option<sea_orm::DatabaseConnection>,
        ingest_concurrency: usize,
    ) -> Self {
        let region = ctx.region();
        let git_helper = git_config
            .filter(|c| c.enabled)
            .map(|c| GitHelper::new(c, proxy));

        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_default();

        // The version this node holds from before a restart: the info
        // series is there before the first check (re-read at every check).
        crate::telemetry::master_data_version(region, &ctx.version_state().current().data_version);

        let config = ctx.config();
        let publisher = MasterPublisher::new(PublisherConfig {
            target: PublishTarget {
                region,
                role: PublishRole::Producer,
                master_dir: config.master_dir.clone(),
                version_path: config.version_path.clone(),
                version_state: ctx.version_state().clone(),
            },
            // The compact JP exports are the syncer's (docs/compact-catalog-exports.md).
            exports: false,
            prune: PrunePolicy::for_producer(config, region),
            db,
            ingest_concurrency,
            git: git_helper,
            // Like the syncer: a push that failed (or a commit a previous
            // process left unpushed) is retried at the same version on the
            // next check, not only with the next version save.
            git_reconcile: true,
            notify_http: http_client.clone(),
            notify: config.master_sync.notify.clone(),
        });

        Self {
            region,
            asset_updaters: Arc::new(AssetUpdaterNotifier::new(
                region,
                asset_updater_servers,
                http_client,
            )),
            ctx,
            versions,
            update_lock: tokio::sync::Mutex::new(()),
            publisher,
            backoff: parking_lot::Mutex::new(VersionBackoff::default()),
            status: Arc::new(ProducerStatus::default()),
        }
    }

    /// The live state of this producer (shared: `/health` reads it while the
    /// producer writes it).
    pub fn status(&self) -> &Arc<ProducerStatus> {
        &self.status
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
        let outcome = self.run_update_check().await;
        crate::telemetry::master_run(self.region, outcome.result, started.elapsed());
        if let Some((step, _)) = outcome.failure {
            crate::telemetry::master_failure(self.region, step);
        }
        self.log_maintenance_transition(outcome.result);
        let retry_at = self.backoff.lock().retry_at(std::time::Instant::now());
        let snapshot = self.status.record(&outcome, retry_at);
        crate::telemetry::master_producer_state(
            self.region,
            snapshot.consecutive_failures,
            snapshot.backoff_until,
        );
    }

    /// Log a maintenance once when the checks start finding it and once
    /// when they stop, not on every check in between (the version sources
    /// leave `UnderMaintenance` to this).
    fn log_maintenance_transition(&self, result: MasterRunResult) {
        let region = self.region.as_str().to_uppercase();
        match maintenance_transition(self.status.last_result(), result) {
            Some(MaintenanceTransition::Started) => warn!(
                "{} The game is under maintenance: version checks go on every tick without counting as failures until it ends",
                region
            ),
            Some(MaintenanceTransition::Over) => {
                info!("{} The game's maintenance is over", region)
            }
            Some(MaintenanceTransition::NoLongerReported) => info!(
                "{} Version checks no longer report maintenance (result: {})",
                region,
                result.as_str()
            ),
            None => {}
        }
    }

    /// One update check under the update lock.
    async fn run_update_check(&self) -> CheckOutcome {
        info!(
            "{} Checking for master data updates...",
            self.region.as_str().to_uppercase()
        );
        let current_version = match self.ctx.version_state().read_file().await {
            Ok(v) => v,
            Err(e) => {
                error!(
                    "{} Failed to load version file: {}",
                    self.region.as_str().to_uppercase(),
                    e
                );
                return CheckOutcome::failed("version_file", Some(e.kind()));
            }
        };
        crate::telemetry::master_data_version(self.region, &current_version.data_version);
        let started = std::time::Instant::now();
        let check = match self.versions.check().await {
            Ok(check) => check,
            // Not a failure: no streak, no failure count and no backoff
            // (the per-version backoff is only ever keyed by a version a
            // check returned).
            Err(crate::error::AppError::UnderMaintenance) => {
                return CheckOutcome::of(MasterRunResult::Maintenance);
            }
            Err(_) => return CheckOutcome::failed("version_check", None),
        };
        let login_response = &check.login;
        let (need_master_update, need_asset_update, need_version_save) =
            self.required_updates(login_response, &current_version);
        let key = VersionKey::of(login_response);
        let retry_ingest = self.publisher.ingest_failed();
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
            return CheckOutcome::of(MasterRunResult::Backoff);
        }
        let outcome = self
            .produce(
                &check,
                current_version,
                (need_master_update, need_asset_update, need_version_save),
            )
            .await;
        match outcome.result {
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
        outcome
    }

    /// Everything after the version check: asset updaters (in the
    /// background), download and decode, then the publish pipeline.
    async fn produce(
        &self,
        check: &VersionCheck<'_>,
        current_version: VersionInfo,
        (need_master_update, need_asset_update, need_version_save): (bool, bool, bool),
    ) -> CheckOutcome {
        let region = self.region.as_str().to_uppercase();
        let login_response = &check.login;
        let remote_app = check.remote_app.as_ref();
        if need_asset_update {
            let app_version = self.login_app_version(remote_app);
            self.asset_updaters.notify(AssetUpdaterPayload::new(
                self.region,
                &login_response.asset_version,
                &login_response.asset_hash,
                &app_version,
            ));
        }
        let retry_ingest = !need_master_update && self.publisher.ingest_failed();
        if retry_ingest {
            warn!(
                "{} Previous DB ingest failed; re-running master update for the current version...",
                region
            );
        }
        let produced = if need_master_update || retry_ingest {
            self.log_master_update(login_response, need_master_update);
            match self
                .download_master_data(check.payloads.as_ref(), login_response)
                .await
            {
                Ok(produced) => Some(produced),
                Err(e) => {
                    error!("{} Failed to update master data: {}", region, e);
                    return CheckOutcome::failed("download", Some(e.kind()));
                }
            }
        } else {
            None
        };
        let wrote_files = produced.is_some();
        let mut publication = Publication {
            produced,
            dump: dump_version(self.ctx.protocol().master_source(), login_response),
            version: need_version_save.then(|| VersionUpdate {
                // The account node's identity, before the merge (forward only).
                adopt: remote_app.map(|app| AdoptIdentity {
                    identity: app.clone(),
                    source: "account node",
                }),
                // The on-disk app identity wins the merge: it belongs to the
                // app-identity push, and this copy may be minutes stale.
                version: VersionInfo {
                    app_version: current_version.app_version.clone(),
                    app_hash: current_version.app_hash.clone(),
                    data_version: login_response.data_version.clone(),
                    asset_version: login_response.asset_version.clone(),
                    asset_hash: login_response.asset_hash.clone(),
                    cdn_version: login_response.cdn_version,
                },
            }),
            notify: need_master_update,
            current_data_version: current_version.data_version,
            ..Publication::default()
        };
        if let Err(e) = self.publisher.run(&mut publication).await {
            match e.stage {
                PublishStage::Version => {
                    error!("{} Failed to save version file: {}", region, e.error)
                }
                _ => error!("{} Failed to update master data: {}", region, e.error),
            }
            return CheckOutcome::failed(e.stage.as_str(), Some(e.error.kind()));
        }
        if wrote_files {
            info!("{} Master data updated", region);
        }
        let published = publication.published.map(|v| v.data_version);
        if let Some(data_version) = &published {
            crate::telemetry::master_data_version(self.region, data_version);
        }
        info!("{} Master data check complete", region);
        CheckOutcome {
            published,
            ..CheckOutcome::of(if need_master_update {
                MasterRunResult::Ok
            } else {
                MasterRunResult::NoChange
            })
        }
    }
}

#[cfg(test)]
#[path = "master_fixture_tests.rs"]
mod fixture_tests;

/// What a check's result says about a maintenance, given the previous
/// check's result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaintenanceTransition {
    /// The checks start finding the game under maintenance.
    Started,
    /// A check got through after a maintenance: the game is back.
    Over,
    /// A check failed after a maintenance for some other reason, which does
    /// not show that the game is back, only that the answer changed.
    NoLongerReported,
}

fn maintenance_transition(
    last_result: Option<&str>,
    result: MasterRunResult,
) -> Option<MaintenanceTransition> {
    let maintenance = MasterRunResult::Maintenance;
    let was = last_result == Some(maintenance.as_str());
    match (was, result) {
        (false, MasterRunResult::Maintenance) => Some(MaintenanceTransition::Started),
        (true, MasterRunResult::Maintenance) | (false, _) => None,
        (true, MasterRunResult::Failed) => Some(MaintenanceTransition::NoLongerReported),
        (true, MasterRunResult::Ok | MasterRunResult::NoChange | MasterRunResult::Backoff) => {
            Some(MaintenanceTransition::Over)
        }
    }
}

#[cfg(test)]
mod tests;
