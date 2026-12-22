//! The master publish pipeline: everything that happens to a region's master
//! directory after new files are in it, shared by the producer
//! ([`super::master::MasterUpdater`], files decoded from the game) and the
//! syncer ([`super::sync::MasterSyncer`], files unpacked from the owner's
//! bundle), so a fix to one of these stages lands on both.
//!
//! One run walks the stages in a fixed order ([`MasterPublisher::run`]):
//!
//! 1. [`PublishStage::Exports`]: the compact catalog exports (the syncer's JP
//!    and EN only), before pruning, so the derived files count as produced
//! 2. [`PublishStage::Prune`]: delete `*.json` files the complete dump did not
//!    produce (`updater::prune`, with every guard; the producer's two-dump rule
//!    keyed by the dump's version)
//! 3. [`PublishStage::Ingest`]: the in-sync DB ingest (`master_database`);
//!    never fails the run, a failure is retried on the next trigger
//! 4. [`PublishStage::Version`]: the new master version through the region's
//!    `VersionState` (`VersionEvent::Published`: file, snapshot, request
//!    headers), with the forward-only adoption of the owner's (or the account
//!    node's) app identity in the same write (`VersionEvent::PublishedAdopting`)
//! 5. [`PublishStage::Git`]: stage, commit and push the master directory
//! 6. [`PublishStage::Notify`]: webhook the region's `master_sync.notify` peers
//!    (the producer, on new master data)
//!
//! A stage that has nothing to do for a run skips itself: the file stages
//! (1-3) only run when the run wrote files ([`Publication::produced`]), the
//! version stage only with a version to publish. The first stage that fails
//! ends the run; git and notify never fail one (their outcome is logged and,
//! for git, recorded).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use tracing::{debug, error, info};

use super::git::GitHelper;
use super::prune::{prune_stale_master_files_of, PrunePolicy};
use crate::client::{VersionEvent, VersionState};
use crate::config::{MasterSyncPeer, ServerRegion};
use crate::error::AppError;
use sekai_core::version::{AppIdentity, VersionInfo};

/// Which pipeline runs a publication. It decides only the wording of the
/// log lines; what runs is configured on the stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublishRole {
    /// The master producer (game download).
    Producer,
    /// The master syncer (the owner's bundle).
    Syncer,
}

/// One stage of the pipeline, in run order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishStage {
    Exports,
    Prune,
    Ingest,
    Version,
    Git,
    Notify,
}

impl PublishStage {
    /// Every stage in run order.
    pub const ORDER: [Self; 6] = [
        Self::Exports,
        Self::Prune,
        Self::Ingest,
        Self::Version,
        Self::Git,
        Self::Notify,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exports => "exports",
            Self::Prune => "prune",
            Self::Ingest => "ingest",
            Self::Version => "version",
            Self::Git => "git",
            Self::Notify => "notify",
        }
    }
}

/// A peer identity adopted (forward only) with the version it publishes, so
/// the version file and its snapshot carry the app identity the master was
/// produced with (`VersionEvent::PublishedAdopting`).
#[derive(Debug, Clone)]
pub(crate) struct AdoptIdentity {
    pub identity: AppIdentity,
    /// The peer, in the log: `"owner"`, `"account node"`.
    pub source: &'static str,
}

/// The version a publication records.
#[derive(Debug, Clone)]
pub(crate) struct VersionUpdate {
    pub adopt: Option<AdoptIdentity>,
    /// Merged into the version file (`VersionEvent::Published`).
    pub version: VersionInfo,
}

/// One run of the pipeline: what the caller hands in and what the stages
/// found out.
#[derive(Debug, Default)]
pub(crate) struct Publication {
    /// The names of every file a complete dump (or bundle unpack) just
    /// wrote, unchanged ones included; `None` when this run wrote no files.
    /// The exports stage adds the files it derives.
    pub produced: Option<HashSet<String>>,
    /// The identity of the dump (`updater::prune`'s two-dump rule: a re-dump
    /// of the same version is not a second dump). `None` disables the key.
    pub dump: Option<String>,
    /// The version to publish, `None` to publish none.
    pub version: Option<VersionUpdate>,
    /// Webhook the `master_sync.notify` peers once the version is published.
    pub notify: bool,
    /// The data version of the directory before this run: the git commit
    /// message when no version is published.
    pub current_data_version: String,
    /// Set by the exports stage: an export was written or removed.
    pub exports_changed: bool,
    /// Set by the version stage: the version file as written.
    pub published: Option<VersionInfo>,
}

/// A failed run: the stage and its error.
#[derive(Debug)]
pub(crate) struct PublishError {
    pub stage: PublishStage,
    pub error: AppError,
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} stage: {}", self.stage.as_str(), self.error)
    }
}

/// The region and directory a pipeline publishes.
pub(crate) struct PublishTarget {
    pub region: ServerRegion,
    pub role: PublishRole,
    pub master_dir: String,
    pub version_path: String,
    pub version_state: Arc<VersionState>,
}

impl PublishTarget {
    fn region_upper(&self) -> String {
        self.region.as_str().to_uppercase()
    }
}

/// One stage of [`MasterPublisher`].
pub(crate) trait PublishStep: Send + Sync {
    fn stage(&self) -> PublishStage;

    /// Run the stage on `publication`; a stage with nothing to do returns
    /// `Ok(())` at once.
    fn run<'a>(
        &'a self,
        target: &'a PublishTarget,
        publication: &'a mut Publication,
    ) -> BoxFuture<'a, Result<(), AppError>>;
}

/// The compact catalog exports (`updater::compact`).
pub(crate) struct ExportStep {
    enabled: bool,
}

impl PublishStep for ExportStep {
    fn stage(&self) -> PublishStage {
        PublishStage::Exports
    }

    fn run<'a>(
        &'a self,
        target: &'a PublishTarget,
        publication: &'a mut Publication,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            if !self.enabled {
                return Ok(());
            }
            let region = target.region;
            let master_dir = PathBuf::from(&target.master_dir);
            let sources = publication.produced.clone();
            let (changed, exports) = tokio::task::spawn_blocking(move || {
                super::compact::ensure_exports(region, &master_dir, sources.as_ref())
            })
            .await
            .map_err(|e| AppError::Internal(format!("compact master export task: {e}")))??;
            if let Some(produced) = publication.produced.as_mut() {
                produced.extend(exports);
            }
            publication.exports_changed = changed;
            Ok(())
        })
    }
}

/// Stale-file pruning after a complete dump (`updater::prune`).
pub(crate) struct PruneStep {
    policy: PrunePolicy,
}

impl PublishStep for PruneStep {
    fn stage(&self) -> PublishStage {
        PublishStage::Prune
    }

    fn run<'a>(
        &'a self,
        target: &'a PublishTarget,
        publication: &'a mut Publication,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            let Some(produced) = publication.produced.clone() else {
                return Ok(());
            };
            let policy = self.policy.clone();
            let master_dir = PathBuf::from(&target.master_dir);
            let version_path = target.version_path.clone();
            let region_upper = target.region_upper();
            let dump = publication.dump.clone();
            tokio::task::spawn_blocking(move || {
                prune_stale_master_files_of(
                    &master_dir,
                    &version_path,
                    &produced,
                    &policy,
                    &region_upper,
                    dump.as_deref(),
                )
            })
            .await
            .map_err(|e| AppError::Internal(format!("prune task: {}", e)))??;
            Ok(())
        })
    }
}

/// The in-sync DB ingest (`master_database`). Best effort: a failure is
/// logged and remembered ([`IngestStep::failed`]) so the next trigger
/// re-runs the files even at an unchanged version; it never fails the run
/// (the files on disk are valid).
pub(crate) struct IngestStep {
    db: Option<sea_orm::DatabaseConnection>,
    concurrency: usize,
    failed: AtomicBool,
}

impl IngestStep {
    async fn ingest(&self, target: &PublishTarget, db: sea_orm::DatabaseConnection) -> bool {
        let region_upper = target.region_upper();
        let producer = target.role == PublishRole::Producer;
        info!(
            "{} Starting database ingestion for {} master data...",
            region_upper,
            if producer { "new" } else { "synced" }
        );
        let engine = match crate::ingest_engine::IngestionEngine::new(db).await {
            Ok(engine) => engine.with_concurrency(self.concurrency),
            Err(e) => {
                if producer {
                    error!(
                        "{} Failed to initialize ingestion engine (skipping DB ingest; will retry on the next cron tick): {e:#}",
                        region_upper
                    );
                } else {
                    error!(
                        "{} Failed to initialize ingestion engine for sync (will retry on next \
trigger): {e:#}",
                        region_upper
                    );
                }
                return false;
            }
        };
        match engine
            .ingest_master_data(&target.master_dir, target.region.as_str())
            .await
        {
            Ok(()) if producer => {
                info!(
                    "{} Master Data successfully ingested into database",
                    region_upper
                );
                true
            }
            Ok(()) => {
                info!("{} Synced master data ingested into database", region_upper);
                true
            }
            Err(e) if producer => {
                error!(
                    "{} Master Data DB ingestion failed (files saved; git mirror and version unaffected; will retry on the next cron tick): {e:#}",
                    region_upper
                );
                false
            }
            Err(e) => {
                error!(
                    "{} Synced master data DB ingestion failed (files saved; will retry on \
next trigger): {e:#}",
                    region_upper
                );
                false
            }
        }
    }
}

impl PublishStep for IngestStep {
    fn stage(&self) -> PublishStage {
        PublishStage::Ingest
    }

    fn run<'a>(
        &'a self,
        target: &'a PublishTarget,
        publication: &'a mut Publication,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            if publication.produced.is_none() {
                return Ok(());
            }
            let Some(db) = self.db.clone() else {
                return Ok(());
            };
            let ok = self.ingest(target, db).await;
            self.failed.store(!ok, Ordering::Relaxed);
            Ok(())
        })
    }
}

/// The new master version through the region's `VersionState`, with the
/// forward-only adoption of a peer's app identity in the same write and
/// apply: an adopted identity never goes live without its version.
pub(crate) struct VersionStep;

impl PublishStep for VersionStep {
    fn stage(&self) -> PublishStage {
        PublishStage::Version
    }

    fn run<'a>(
        &'a self,
        target: &'a PublishTarget,
        publication: &'a mut Publication,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            let Some(update) = publication.version.take() else {
                return Ok(());
            };
            // Serving requests need the published data/asset headers too,
            // not only a new app identity, or every call goes out with the
            // old data version and the game answers 426 until a relogin
            // supplies the new one.
            let event = match update.adopt {
                // The on-disk values otherwise win the merge (they belong to
                // the app-identity push), so the peer's identity is an
                // explicit, forward-only override.
                Some(adopt) if adopt.identity.is_known() => VersionEvent::PublishedAdopting {
                    version: update.version,
                    identity: adopt.identity,
                    source: adopt.source,
                },
                _ => VersionEvent::Published(update.version),
            };
            let merged = target.version_state.apply(event).await?.version;
            publication.published = Some(merged);
            Ok(())
        })
    }
}

/// What happened the last time this region's mirror was pushed. `reason` is a
/// closed set rather than the git error text: this is reported by `/health`,
/// and git's stderr carries remote URLs and local paths. The full error is in
/// the log line emitted next to it.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitPushState {
    pub ok: bool,
    pub at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<GitPushFailure>,
}

/// Why a push did not land, in terms an operator can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GitPushFailure {
    /// The mirror carries commits this clone does not have; reconcile by hand.
    RemoteDiverged,
    /// Transport, credentials or the git invocation itself failed.
    PushFailed,
}

impl GitPushFailure {
    fn of(error: &AppError) -> Self {
        match error {
            AppError::UpstreamData(message) if message.contains("diverged") => Self::RemoteDiverged,
            _ => Self::PushFailed,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RemoteDiverged => "remote_diverged",
            Self::PushFailed => "push_failed",
        }
    }
}

/// Git publication of the master directory (`GitHelper`: wall-clock timeout,
/// fetch before commit). Pushes after a published version; with `reconcile`
/// (the producer and the syncer) also after an export change and while a
/// push is pending (none succeeded in this process yet), so a failed push is
/// retried at the same version and a restarted node reconciles its worktree
/// once.
pub(crate) struct GitStep {
    helper: Option<GitHelper>,
    reconcile: bool,
    state: parking_lot::Mutex<Option<GitPushState>>,
    /// After failed pushes: how many in a row, and when a reconcile (a push
    /// without a new version or export change) may run again.
    backoff: parking_lot::Mutex<GitBackoff>,
}

/// The wait before the first reconcile after a failed push, doubled per
/// failure up to [`GIT_RECONCILE_BACKOFF_MAX`]. A dead remote then costs a
/// fetch and a push (each up to the git timeout, under the region's update
/// or sync lock) every half hour instead of on every check.
const GIT_RECONCILE_BACKOFF_BASE: Duration = Duration::from_secs(60);
const GIT_RECONCILE_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Default)]
struct GitBackoff {
    failures: u32,
    until: Option<Instant>,
}

impl GitBackoff {
    /// The wait after `failures` failed pushes in a row.
    fn wait(failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(16);
        GIT_RECONCILE_BACKOFF_BASE
            .saturating_mul(1u32 << doublings)
            .min(GIT_RECONCILE_BACKOFF_MAX)
    }

    fn record(&mut self, ok: bool, now: Instant) {
        if ok {
            *self = Self::default();
        } else {
            self.failures = self.failures.saturating_add(1);
            self.until = Some(now + Self::wait(self.failures));
        }
    }

    /// The time left before the next reconcile, `None` when it may run.
    fn remaining(&self, now: Instant) -> Option<Duration> {
        self.until
            .and_then(|until| until.checked_duration_since(now))
            .filter(|left| !left.is_zero())
    }
}

impl GitStep {
    /// An enabled mirror needs reconciliation until its first successful
    /// check in this process, including when a previous process died during
    /// a push.
    pub(crate) fn pending(&self) -> bool {
        self.helper.is_some() && self.state.lock().as_ref().is_none_or(|state| !state.ok)
    }

    fn record(&self, ok: bool, reason: Option<GitPushFailure>) {
        self.backoff.lock().record(ok, Instant::now());
        *self.state.lock() = Some(GitPushState {
            ok,
            at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            reason,
        });
    }

    async fn push(&self, target: &PublishTarget, helper: GitHelper, data_version: String) {
        let master_dir = target.master_dir.clone();
        let region_upper = target.region_upper();
        let synced = target.role == PublishRole::Syncer;
        let push =
            tokio::task::spawn_blocking(move || helper.push_changes(&master_dir, &data_version))
                .await;
        match push {
            Ok(Ok(pushed)) => {
                if pushed {
                    if synced {
                        info!("{} Git pushed synced changes successfully", region_upper);
                    } else {
                        info!("{} Git pushed changes successfully", region_upper);
                    }
                }
                self.record(true, None);
            }
            Ok(Err(e)) => {
                if synced {
                    error!("{} Git push after sync failed: {}", region_upper, e);
                } else {
                    error!("{} Git push failed: {}", region_upper, e);
                }
                self.record(false, Some(GitPushFailure::of(&e)));
            }
            Err(e) => {
                if synced {
                    error!("{} Git push task after sync failed: {}", region_upper, e);
                } else {
                    error!("{} Git push task failed: {}", region_upper, e);
                }
                self.record(false, Some(GitPushFailure::PushFailed));
            }
        }
    }
}

impl PublishStep for GitStep {
    fn stage(&self) -> PublishStage {
        PublishStage::Git
    }

    fn run<'a>(
        &'a self,
        target: &'a PublishTarget,
        publication: &'a mut Publication,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            let Some(helper) = self.helper.clone() else {
                return Ok(());
            };
            // New content (a version, an export change) is pushed at once; a
            // reconcile of a pending push waits out the backoff of the
            // failures before it.
            let news =
                publication.published.is_some() || (self.reconcile && publication.exports_changed);
            let reconcile = self.reconcile && self.pending();
            if !news && !reconcile {
                return Ok(());
            }
            if !news {
                if let Some(left) = self.backoff.lock().remaining(Instant::now()) {
                    debug!(
                        "{} Git mirror still pending; next reconcile in {} s",
                        target.region_upper(),
                        left.as_secs()
                    );
                    return Ok(());
                }
            }
            let data_version = match &publication.published {
                Some(version) => version.data_version.clone(),
                None => {
                    if self.pending() {
                        // The version is saved before pushing: after a crash
                        // or a failed push the commit may still be local.
                        info!(
                            "{} Reconciling git mirror at the current version...",
                            target.region_upper()
                        );
                    }
                    publication.current_data_version.clone()
                }
            };
            self.push(target, helper, data_version).await;
            Ok(())
        })
    }
}

/// `POST /internal/master-updated` to the region's `master_sync.notify`
/// peers once a version with new master data is published. Best effort.
pub(crate) struct NotifyStep {
    http: reqwest::Client,
    peers: Vec<MasterSyncPeer>,
}

impl PublishStep for NotifyStep {
    fn stage(&self) -> PublishStage {
        PublishStage::Notify
    }

    fn run<'a>(
        &'a self,
        target: &'a PublishTarget,
        publication: &'a mut Publication,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            if !publication.notify {
                return Ok(());
            }
            let Some(published) = &publication.published else {
                return Ok(());
            };
            super::master::notify_sync_peers(
                &self.http,
                target.region,
                &self.peers,
                &published.data_version,
            )
            .await;
            Ok(())
        })
    }
}

/// How a [`MasterPublisher`] is put together.
pub(crate) struct PublisherConfig {
    pub target: PublishTarget,
    /// Write the compact catalog exports.
    pub exports: bool,
    pub prune: PrunePolicy,
    /// The in-sync ingest's database and file concurrency.
    pub db: Option<sea_orm::DatabaseConnection>,
    pub ingest_concurrency: usize,
    pub git: Option<GitHelper>,
    /// Retry pending pushes and push export changes without a new version.
    pub git_reconcile: bool,
    /// The client for the notify webhooks and the peers to call.
    pub notify_http: reqwest::Client,
    pub notify: Vec<MasterSyncPeer>,
}

/// The pipeline of one region: its stages, in order, and their state.
pub(crate) struct MasterPublisher {
    target: PublishTarget,
    exports: ExportStep,
    prune: PruneStep,
    ingest: IngestStep,
    version: VersionStep,
    git: GitStep,
    notify: NotifyStep,
}

impl MasterPublisher {
    pub(crate) fn new(config: PublisherConfig) -> Self {
        Self {
            target: config.target,
            exports: ExportStep {
                enabled: config.exports,
            },
            prune: PruneStep {
                policy: config.prune,
            },
            ingest: IngestStep {
                db: config.db,
                concurrency: config.ingest_concurrency,
                failed: AtomicBool::new(false),
            },
            version: VersionStep,
            git: GitStep {
                helper: config.git,
                reconcile: config.git_reconcile,
                state: parking_lot::Mutex::new(None),
                backoff: parking_lot::Mutex::new(GitBackoff::default()),
            },
            notify: NotifyStep {
                http: config.notify_http,
                peers: config.notify,
            },
        }
    }

    /// The stages in run order.
    fn steps(&self) -> [&dyn PublishStep; 6] {
        [
            &self.exports,
            &self.prune,
            &self.ingest,
            &self.version,
            &self.git,
            &self.notify,
        ]
    }

    /// Run every stage on `publication`, in order, up to the first failure.
    pub(crate) async fn run(&self, publication: &mut Publication) -> Result<(), PublishError> {
        for step in self.steps() {
            step.run(&self.target, publication)
                .await
                .map_err(|error| PublishError {
                    stage: step.stage(),
                    error,
                })?;
        }
        Ok(())
    }

    /// Whether the last in-sync ingest failed (the next trigger re-runs the
    /// files at an unchanged version).
    pub(crate) fn ingest_failed(&self) -> bool {
        self.ingest.failed.load(Ordering::Relaxed)
    }

    /// The last git push outcome, `None` before the first attempt or when
    /// git is off.
    pub(crate) fn git_state(&self) -> Option<GitPushState> {
        self.git.state.lock().clone()
    }

    /// Whether git is on and no push succeeded in this process yet.
    pub(crate) fn git_push_pending(&self) -> bool {
        self.git.pending()
    }

    /// End the reconcile backoff now, as if it had run out.
    #[cfg(test)]
    pub(crate) fn expire_git_backoff(&self) {
        self.git.backoff.lock().until = None;
    }

    /// Failed pushes in a row (the reconcile backoff's count).
    #[cfg(test)]
    pub(crate) fn git_failures(&self) -> u32 {
        self.git.backoff.lock().failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("haruki_publish_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn version(data: &str) -> VersionInfo {
        VersionInfo {
            app_version: "6.0.0".to_string(),
            app_hash: "h".to_string(),
            data_version: data.to_string(),
            asset_version: "a".to_string(),
            asset_hash: "ah".to_string(),
            cdn_version: 1,
        }
    }

    fn publisher(
        root: &std::path::Path,
        role: PublishRole,
        git: Option<GitHelper>,
    ) -> MasterPublisher {
        let version_path = root.join("version.json").to_string_lossy().into_owned();
        std::fs::write(&version_path, sonic_rs::to_string(&version("1")).unwrap()).unwrap();
        let master_dir = root.join("master");
        std::fs::create_dir_all(&master_dir).unwrap();
        MasterPublisher::new(PublisherConfig {
            target: PublishTarget {
                region: ServerRegion::Jp,
                role,
                master_dir: master_dir.to_string_lossy().into_owned(),
                version_path: version_path.clone(),
                version_state: Arc::new(VersionState::new(ServerRegion::Jp, &version_path, false)),
            },
            exports: false,
            prune: PrunePolicy {
                pending_path: Some(root.join("pending.json")),
                ..PrunePolicy::default()
            },
            db: None,
            ingest_concurrency: 1,
            git,
            git_reconcile: role == PublishRole::Syncer,
            notify_http: reqwest::Client::new(),
            notify: Vec::new(),
        })
    }

    #[test]
    fn stages_run_in_the_documented_order() {
        let root = temp_dir();
        let publisher = publisher(&root, PublishRole::Producer, None);
        let order: Vec<PublishStage> = publisher.steps().iter().map(|s| s.stage()).collect();
        assert_eq!(order, PublishStage::ORDER);
        let names: Vec<&str> = order.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            names,
            ["exports", "prune", "ingest", "version", "git", "notify"]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Without files and without a version, a run touches nothing.
    #[tokio::test]
    async fn an_empty_publication_changes_nothing() {
        let root = temp_dir();
        let publisher = publisher(&root, PublishRole::Producer, None);
        std::fs::write(root.join("master/kept.json"), "[]").unwrap();
        let before = std::fs::read(root.join("version.json")).unwrap();
        let mut publication = Publication::default();
        publisher.run(&mut publication).await.unwrap();
        assert!(publication.published.is_none());
        assert!(root.join("master/kept.json").exists());
        assert_eq!(std::fs::read(root.join("version.json")).unwrap(), before);
        assert!(!root.join("pending.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A failing stage ends the run and names itself; later stages (the
    /// version save here) do not run.
    #[tokio::test]
    async fn the_first_failing_stage_ends_the_run() {
        let root = temp_dir();
        let publisher = publisher(&root, PublishRole::Producer, None);
        // The prune stage cannot read a master directory that is not one.
        std::fs::remove_dir_all(root.join("master")).unwrap();
        std::fs::write(root.join("master"), "not a directory").unwrap();
        let mut publication = Publication {
            produced: Some(["a.json".to_string()].into_iter().collect()),
            version: Some(VersionUpdate {
                adopt: None,
                version: version("2"),
            }),
            ..Publication::default()
        };
        let error = publisher.run(&mut publication).await.unwrap_err();
        assert_eq!(error.stage, PublishStage::Prune);
        assert!(error.to_string().starts_with("prune stage: "));
        assert!(publication.published.is_none());
        let on_disk: VersionInfo =
            sonic_rs::from_slice(&std::fs::read(root.join("version.json")).unwrap()).unwrap();
        assert_eq!(on_disk.data_version, "1");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The version stage adopts a newer peer identity before the merge and
    /// publishes through the region's state (file, snapshot, headers).
    #[tokio::test]
    async fn version_stage_adopts_forward_then_publishes() {
        let root = temp_dir();
        let publisher = publisher(&root, PublishRole::Producer, None);
        let identity = |v: &str| AppIdentity {
            app_version: v.to_string(),
            app_hash: "peer".to_string(),
        };
        let mut publication = Publication {
            version: Some(VersionUpdate {
                adopt: Some(AdoptIdentity {
                    identity: identity("6.1.0"),
                    source: "account node",
                }),
                version: version("2"),
            }),
            ..Publication::default()
        };
        publisher.run(&mut publication).await.unwrap();
        let published = publication.published.unwrap();
        assert_eq!(published.data_version, "2");
        assert_eq!(published.app_version, "6.1.0");
        assert!(root.join("2.json").exists(), "the snapshot is written");
        let headers = publisher.target.version_state.headers();
        assert_eq!(headers.get("X-Data-Version").unwrap(), "2");

        // An older peer never rolls the file back.
        let mut publication = Publication {
            version: Some(VersionUpdate {
                adopt: Some(AdoptIdentity {
                    identity: identity("6.0.1"),
                    source: "owner",
                }),
                version: version("3"),
            }),
            ..Publication::default()
        };
        publisher.run(&mut publication).await.unwrap();
        assert_eq!(publication.published.unwrap().app_version, "6.1.0");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn git_reconcile_backoff_doubles_to_a_cap_and_resets_on_success() {
        let minute = Duration::from_secs(60);
        assert_eq!(GitBackoff::wait(1), minute);
        assert_eq!(GitBackoff::wait(2), 2 * minute);
        assert_eq!(GitBackoff::wait(5), 16 * minute);
        assert_eq!(GitBackoff::wait(6), 30 * minute);
        assert_eq!(GitBackoff::wait(u32::MAX), 30 * minute);

        let now = Instant::now();
        let mut backoff = GitBackoff::default();
        assert_eq!(backoff.remaining(now), None);
        backoff.record(false, now);
        backoff.record(false, now);
        assert_eq!(backoff.failures, 2);
        assert_eq!(backoff.remaining(now), Some(2 * minute));
        assert_eq!(backoff.remaining(now + 2 * minute), None, "run out");
        backoff.record(true, now);
        assert_eq!(backoff.failures, 0);
        assert_eq!(backoff.remaining(now), None);
    }

    /// After a failed push, a reconcile (no version, no export change) waits
    /// out the backoff; a new version is pushed at once.
    #[tokio::test]
    async fn a_failed_push_backs_off_reconciles_but_not_new_versions() {
        let root = temp_dir();
        let git = GitHelper::new(
            &crate::config::GitConfig {
                enabled: true,
                ..serde_yaml::from_str("{}").unwrap()
            },
            None,
        );
        let syncer = publisher(&root, PublishRole::Syncer, Some(git));
        // No master directory: every push fails before git runs.
        std::fs::remove_dir_all(root.join("master")).unwrap();
        syncer.run(&mut Publication::default()).await.unwrap();
        assert_eq!(syncer.git_failures(), 1);
        syncer.run(&mut Publication::default()).await.unwrap();
        assert_eq!(syncer.git_failures(), 1, "backing off");
        let mut publication = Publication {
            version: Some(VersionUpdate {
                adopt: None,
                version: version("2"),
            }),
            ..Publication::default()
        };
        syncer.run(&mut publication).await.unwrap();
        assert_eq!(syncer.git_failures(), 2, "a new version is not held back");
        syncer.run(&mut Publication::default()).await.unwrap();
        assert_eq!(syncer.git_failures(), 2);
        syncer.expire_git_backoff();
        syncer.run(&mut Publication::default()).await.unwrap();
        assert_eq!(syncer.git_failures(), 3);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The producer pushes only after a published version; the syncer also
    /// reconciles a pending mirror without one. Both record the outcome.
    #[tokio::test]
    async fn git_runs_after_a_version_and_reconciles_only_for_the_syncer() {
        let root = temp_dir();
        let git = GitHelper::new(
            &crate::config::GitConfig {
                enabled: true,
                ..serde_yaml::from_str("{}").unwrap()
            },
            None,
        );
        let producer = publisher(&root, PublishRole::Producer, Some(git.clone()));
        // No master directory: every push fails before git runs.
        std::fs::remove_dir_all(root.join("master")).unwrap();
        assert!(producer.git_push_pending());
        producer.run(&mut Publication::default()).await.unwrap();
        assert!(producer.git_state().is_none(), "no version, no push");
        let mut publication = Publication {
            version: Some(VersionUpdate {
                adopt: None,
                version: version("2"),
            }),
            ..Publication::default()
        };
        producer.run(&mut publication).await.unwrap();
        let state = producer.git_state().unwrap();
        assert!(!state.ok);
        assert_eq!(state.reason, Some(GitPushFailure::PushFailed));

        let syncer_root = temp_dir();
        let syncer = publisher(&syncer_root, PublishRole::Syncer, Some(git));
        std::fs::remove_dir_all(syncer_root.join("master")).unwrap();
        syncer.run(&mut Publication::default()).await.unwrap();
        assert!(
            syncer.git_state().is_some(),
            "a pending mirror is reconciled without a new version"
        );
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(syncer_root).unwrap();
    }
}
