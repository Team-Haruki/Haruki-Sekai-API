//! Master-data synchronization from a peer node (the region's "owner").
//!
//! The owner node downloads master data from the game/CDN with its own
//! accounts (see [`super::master::MasterUpdater`]); other nodes pull the
//! result from the owner over the internal network instead. Two triggers feed
//! [`MasterSyncer::sync_once`]: the owner's webhook (`POST
//! /internal/master-updated`, immediate) and a fallback cron poll comparing
//! versions, so a missed webhook self-heals. The bundle is a plain tar of the
//! owner's master directory plus its version file (transport compression is
//! negotiated per-request via Accept-Encoding, unless `compress_bundle` is
//! off); after unpacking, the same publish pipeline as a locally downloaded
//! update runs (`updater::publish`: exports, prune, ingest, version, git), so a
//! pulling node can still be the git publisher. Unpacking leaves a file whose bytes did not change untouched, so
//! its mtime (and with it git's index and the digest caches) stays valid.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

use super::git::GitHelper;
use super::prune::PrunePolicy;
use super::publish::{
    AdoptIdentity, MasterPublisher, Publication, PublishRole, PublishTarget, PublisherConfig,
    VersionUpdate,
};
use crate::client::{VersionError, VersionEvent, VersionState};
use crate::config::{Config, ServerRegion};
use crate::error::AppError;
use sekai_core::fs::is_safe_path_component;
use sekai_core::version::{AppIdentity, VersionInfo};

/// Name of the tar entry carrying the owner's version file (defined with the
/// bundle format in `sekai-core`).
pub use sekai_core::manifest::BUNDLE_VERSION_ENTRY;

/// The git push state moved to the shared publish pipeline.
pub use super::publish::{GitPushFailure, GitPushState};

/// A bundle's embedded version (when present) and its master file names.
type UnpackedBundle = (Option<VersionInfo>, HashSet<String>);

/// How a sync cycle that did not fail ended.
enum SyncDone {
    /// Another sync of the region was running.
    Skipped,
    /// Nothing new from the owner; whether the export backfill changed files.
    UpToDate { exports_changed: bool },
    /// A bundle was pulled and published.
    Synced,
}

/// Decide whether the remote (owner) master state warrants a pull: the owner
/// is authoritative, so any dataVersion difference counts, as does a newer
/// Nuverse cdnVersion.
fn need_sync(remote: &VersionInfo, local: &VersionInfo) -> bool {
    (!remote.data_version.trim().is_empty() && remote.data_version != local.data_version)
        || remote.cdn_version > local.cdn_version
}

pub struct MasterSyncer {
    region: ServerRegion,
    master_dir: String,
    version_path: String,
    /// The owner's `/internal` API (`master_sync.source_url`, `source_token`).
    source: sekai_internal::InternalClient,
    /// Let the owner compress the bundle (see `MasterSyncConfig`).
    compress_bundle: bool,
    /// The region's version identity: every version-file write of the sync
    /// goes through it, serialized with any local updaters for the region,
    /// and the headers of the region's client, when this node serves the
    /// region ([`VersionState::has_client`]), follow.
    version_state: Arc<VersionState>,
    /// Collapses concurrent triggers (webhook + poll) into one running sync.
    sync_lock: tokio::sync::Mutex<()>,
    /// Set when a sync was skipped because the lock was held, so whoever
    /// held it ([`Self::try_pause`]) can run the skipped sync afterwards.
    skipped_sync: AtomicBool,
    /// Set from the start of a bundle unpack until its version file is
    /// written: the directory may be half unpacked meanwhile.
    unpack_incomplete: AtomicBool,
    /// Everything after the unpack (`updater::publish`): the compact exports,
    /// stale-file pruning (the bundle is the owner's whole master directory,
    /// so it is the authoritative file set), the in-sync ingest (its failure
    /// makes the next trigger re-pull at an unchanged version), the version,
    /// git (its last outcome reported on `/health`; a failed push is retried
    /// at the same version and a restarted node reconciles once).
    publisher: MasterPublisher,
}

impl MasterSyncer {
    /// Keep syncs of this region from starting while the caller reads its
    /// directory (the registry's publish retry). `None` while a sync is
    /// running: the directory may be half unpacked then.
    pub fn try_pause(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        self.sync_lock.try_lock().ok()
    }

    /// Whether a sync was skipped (see [`Self::sync_once`]) since the last
    /// call, clearing the mark. A pause holder calls it after releasing the
    /// lock, so a webhook that arrived meanwhile is not lost.
    pub fn take_skipped_sync(&self) -> bool {
        self.skipped_sync.swap(false, Ordering::AcqRel)
    }

    /// Whether the directory holds a complete unpack: no bundle unpack has
    /// started since the last one whose version file was written. False
    /// after a sync failed between unpacking and recording its version, until
    /// a sync completes.
    pub fn directory_settled(&self) -> bool {
        !self.unpack_incomplete.load(Ordering::Acquire)
    }

    /// Pull-and-apply one sync cycle. Returns Ok(true) when new master data
    /// was applied, Ok(false) when already up to date or a sync is running.
    pub async fn sync_once(&self) -> Result<bool, AppError> {
        use crate::telemetry::MasterSyncResult;
        let started = std::time::Instant::now();
        let outcome = self.run_sync().await;
        let (result, failed_step) = match &outcome {
            Ok(SyncDone::Skipped) => (MasterSyncResult::Skipped, None),
            Ok(SyncDone::UpToDate { .. }) => (MasterSyncResult::UpToDate, None),
            Ok(SyncDone::Synced) => (MasterSyncResult::Synced, None),
            Err((step, _)) => (MasterSyncResult::Failed, Some(*step)),
        };
        crate::telemetry::master_sync(self.region, result, failed_step, started.elapsed());
        match outcome {
            Ok(SyncDone::Skipped) => Ok(false),
            Ok(SyncDone::UpToDate { exports_changed }) => Ok(exports_changed),
            Ok(SyncDone::Synced) => Ok(true),
            Err((_, error)) => Err(error),
        }
    }

    /// One sync cycle; a failure names its step (the `step` label of
    /// `haruki_sekai_master_sync_failures_total`).
    async fn run_sync(&self) -> Result<SyncDone, (&'static str, AppError)> {
        let _guard = match self.sync_lock.try_lock() {
            Ok(g) => g,
            Err(_) => {
                self.skipped_sync.store(true, Ordering::Release);
                info!(
                    "{} Master sync already in progress, skipping",
                    self.region.as_str().to_uppercase()
                );
                return Ok(SyncDone::Skipped);
            }
        };
        let remote = self
            .fetch_remote_version()
            .await
            .map_err(|e| ("owner_version", e))?;
        let local = self.load_local_version().await;
        crate::telemetry::master_data_version(self.region, &local.data_version);
        let need = need_sync(&remote, &local);
        let retry_ingest = !need && self.publisher.ingest_failed();
        if !need && !retry_ingest {
            self.follow_owner_app_identity(&remote)
                .await
                .map_err(|e| ("identity", e))?;
            // No new files: only the export backfill and git run. The git
            // stage reconciles once after every start, then retries failures
            // after a backoff (it pushes while pending, or after an export
            // change).
            let mut publication = Publication {
                current_data_version: local.data_version,
                ..Publication::default()
            };
            self.publisher
                .run(&mut publication)
                .await
                .map_err(|e| ("publish", e.error))?;
            return Ok(SyncDone::UpToDate {
                exports_changed: publication.exports_changed,
            });
        }
        if retry_ingest {
            warn!(
                "{} Previous sync ingest failed; re-pulling current version...",
                self.region.as_str().to_uppercase()
            );
        } else {
            info!(
                "{} Master sync: remote dataVersion {} (local {}), pulling bundle...",
                self.region.as_str().to_uppercase(),
                remote.data_version,
                if local.data_version.is_empty() {
                    "<none>"
                } else {
                    &local.data_version
                }
            );
        }

        // The bundle embeds the owner's version file as snapshotted at tar
        // time; prefer it over the separately fetched version so the recorded
        // version always matches the files actually written.
        self.unpack_incomplete.store(true, Ordering::Release);
        let (bundle_version, produced) = self.pull_and_unpack().await.map_err(|e| ("bundle", e))?;
        let version = bundle_version.unwrap_or(remote);
        let mut publication = Publication {
            produced: Some(produced),
            version: Some(VersionUpdate {
                // The owner's appVersion/appHash (what its accounts logged in
                // with) replace this node's in the same write as the version
                // (the merge otherwise lets on-disk values win); forward
                // only, like every peer adoption. A served region's headers
                // take both at once (`VersionEvent::PublishedAdopting`).
                adopt: Some(AdoptIdentity {
                    identity: AppIdentity {
                        app_version: version.app_version.clone(),
                        app_hash: version.app_hash.clone(),
                    },
                    source: "owner",
                }),
                // Like the producer: serving requests get the synced
                // data/asset headers too.
                version,
            }),
            current_data_version: local.data_version,
            ..Publication::default()
        };
        self.publisher
            .run(&mut publication)
            .await
            .map_err(|e| ("publish", e.error))?;
        // The version file is written (the stages after it never fail), so
        // the directory is a complete unpack again. The sync lock is held
        // until this returns, so nobody reads the directory in between.
        self.unpack_incomplete.store(false, Ordering::Release);
        let merged = publication.published.ok_or_else(|| {
            (
                "publish",
                AppError::Internal("sync published no version".to_string()),
            )
        })?;
        crate::telemetry::master_data_version(self.region, &merged.data_version);
        info!(
            "{} Master sync complete (dataVersion {})",
            self.region.as_str().to_uppercase(),
            merged.data_version
        );
        Ok(SyncDone::Synced)
    }

    /// Adopt the owner's app identity from `owner` (its version file or the
    /// bundle's copy) forward only (`VersionEvent::OwnerAdopt`). A missing
    /// local version file is left to the version merge, which takes the
    /// owner's identity as is. Returns whether the file changed.
    async fn adopt_owner_app_identity(&self, owner: &VersionInfo) -> Result<bool, VersionError> {
        let owner_app = AppIdentity {
            app_version: owner.app_version.clone(),
            app_hash: owner.app_hash.clone(),
        };
        if !owner_app.is_known() || !self.version_file_exists().await {
            return Ok(false);
        }
        self.version_state
            .apply(VersionEvent::OwnerAdopt {
                identity: owner_app,
                source: "owner",
            })
            .await
            .map(|applied| applied.file_changed)
    }

    async fn version_file_exists(&self) -> bool {
        tokio::fs::try_exists(&self.version_path)
            .await
            .unwrap_or(false)
    }

    /// The outcome of a version write that only a local client re-applies:
    /// without one, a failed re-read after the write is not an error.
    fn written(&self, result: Result<bool, VersionError>) -> Result<bool, AppError> {
        match result {
            Ok(changed) => Ok(changed),
            Err(VersionError::Apply {
                file_changed,
                error,
            }) => match self.version_state.has_client() {
                true => Err(error),
                false => Ok(file_changed),
            },
            Err(VersionError::Persist(e)) => Err(e),
        }
    }

    /// Write an authoritative app identity (the registry's own `PUT /v1/app`)
    /// into this node's version file unconditionally, a downgrade included
    /// (`VersionEvent::Pushed`), so the forward-only adoption cannot keep a
    /// corrected version out of it. Returns whether the file changed; a
    /// missing file is left alone.
    pub async fn store_app_identity(&self, app: &AppIdentity) -> Result<bool, AppError> {
        if !self.version_file_exists().await {
            return Ok(false);
        }
        let result = self
            .version_state
            .apply(VersionEvent::Pushed(app.clone()))
            .await
            .map(|applied| applied.file_changed);
        self.written(result)
    }

    /// Follow an app-identity change on the owner while its master data is
    /// unchanged: an app-identity push lands on the owner only, and waiting
    /// for the next master update would leave this node (and a registry's
    /// `current`) on the old appVersion.
    async fn follow_owner_app_identity(&self, owner: &VersionInfo) -> Result<(), AppError> {
        let result = self.adopt_owner_app_identity(owner).await;
        self.written(result).map(|_| ())
    }

    /// The owner's version file. Its endpoint answers the bare file on
    /// success and the error envelope on failure; both are read, so an owner
    /// that cannot read its version file is reported as such rather than as
    /// an undecodable version.
    async fn fetch_remote_version(&self) -> Result<VersionInfo, AppError> {
        use sekai_internal::CallError;
        self.source
            .master_version(self.region.as_str())
            .await
            .map_err(|e| match e {
                CallError::Send(e) => AppError::NetworkError(format!("sync source: {}", e)),
                CallError::Status { status, .. } => AppError::NetworkError(format!(
                    "sync source version endpoint returned {}",
                    status
                )),
                CallError::Body(e) => AppError::ParseError(format!("sync source version: {}", e)),
                CallError::Decode(e) => AppError::ParseError(format!("sync source version: {}", e)),
                e @ CallError::Remote(_) => {
                    AppError::NetworkError(format!("sync source version endpoint reported {}", e))
                }
            })
    }

    async fn load_local_version(&self) -> VersionInfo {
        match tokio::fs::read(&self.version_path).await {
            Ok(data) => sonic_rs::from_slice(&data).unwrap_or_default(),
            Err(_) => VersionInfo::default(),
        }
    }

    /// Download the owner's bundle to a temp file, then unpack it into
    /// `master_dir` (each file written via temp+rename, matching the local
    /// updater's per-file atomicity). Returns the bundle's embedded version and
    /// the names of the master files it carried.
    async fn pull_and_unpack(&self) -> Result<UnpackedBundle, AppError> {
        use sekai_internal::CallError;
        let resp = self
            .source
            .master_bundle(self.region.as_str(), self.compress_bundle)
            .await
            .map_err(|e| match e {
                CallError::Send(e) => AppError::NetworkError(format!("sync source: {}", e)),
                CallError::Status { status, .. } => AppError::NetworkError(format!(
                    "sync source bundle endpoint returned {}",
                    status
                )),
                // An error envelope instead of a tar: never unpacked.
                e => AppError::NetworkError(format!("sync source bundle endpoint reported {}", e)),
            })?;

        let tmp_tar = std::env::temp_dir().join(format!(
            "haruki-master-pull-{}-{}.tar",
            self.region.as_str(),
            uuid::Uuid::new_v4()
        ));
        let result = async {
            let mut file = tokio::io::BufWriter::with_capacity(
                sekai_core::fs::FILE_STREAM_CHUNK,
                tokio::fs::File::create(&tmp_tar).await?,
            );
            let mut stream = resp.bytes_stream();
            let mut received = 0u64;
            let streamed = async {
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|e| AppError::NetworkError(e.to_string()))?;
                    received += chunk.len() as u64;
                    file.write_all(&chunk).await?;
                }
                Ok::<(), AppError>(())
            }
            .await;
            crate::telemetry::master_sync_bundle_bytes(self.region, received);
            streamed?;
            file.flush().await?;
            drop(file);

            tokio::fs::create_dir_all(&self.master_dir).await?;
            let tar_path = tmp_tar.clone();
            let master_dir = PathBuf::from(&self.master_dir);
            let region_upper = self.region.as_str().to_uppercase();
            tokio::task::spawn_blocking(move || {
                unpack_master_tar(&tar_path, &master_dir, &region_upper)
            })
            .await
            .map_err(|e| AppError::Internal(format!("unpack task: {}", e)))?
        }
        .await;
        let _ = tokio::fs::remove_file(&tmp_tar).await;
        result
    }

    /// The last git push outcome for this region, `None` before the first
    /// attempt or when this node does not push at all.
    pub fn git_state(&self) -> Option<GitPushState> {
        self.publisher.git_state()
    }

    /// An enabled mirror needs reconciliation until its first successful check
    /// in this process, including when a previous process died during a push.
    pub fn git_push_pending(&self) -> bool {
        self.publisher.git_push_pending()
    }
}

/// Unpack a master bundle tar: every entry must be a bare `<name>.json`
/// filename (no directories, no dot segments); anything else is skipped with a
/// warning. Files are written via temp+rename so concurrent readers never see
/// partial content. Returns the embedded version entry, when present, and the
/// names of the master files written.
fn unpack_master_tar(
    tar_path: &Path,
    master_dir: &Path,
    region_upper: &str,
) -> Result<UnpackedBundle, AppError> {
    use std::io::Read;

    let file = std::fs::File::open(tar_path)?;
    let mut archive = tar::Archive::new(std::io::BufReader::new(file));
    let mut version: Option<VersionInfo> = None;
    let mut written = 0usize;
    let mut unchanged = 0usize;
    let mut skipped = 0usize;
    let mut produced = HashSet::new();
    for entry in archive.entries().map_err(AppError::from)? {
        let mut entry = entry.map_err(AppError::from)?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = match entry.path() {
            Ok(p) => p.to_string_lossy().into_owned(),
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if !is_safe_path_component(&name) || !name.ends_with(".json") {
            warn!("{} Skipping unsafe bundle entry {:?}", region_upper, name);
            skipped += 1;
            continue;
        }
        let mut contents = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut contents).map_err(AppError::from)?;
        if name == BUNDLE_VERSION_ENTRY {
            match sonic_rs::from_slice::<VersionInfo>(&contents) {
                Ok(v) => version = Some(v),
                Err(e) => warn!("{} Invalid bundle version entry: {}", region_upper, e),
            }
            continue;
        }
        let target = master_dir.join(&name);
        if same_file_contents(&target, &contents) {
            // Rewriting identical bytes would only bump the mtime, which makes
            // git and the digest caches re-hash the file.
            unchanged += 1;
        } else {
            let tmp = master_dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
            std::fs::write(&tmp, &contents)?;
            std::fs::rename(&tmp, &target)?;
            written += 1;
        }
        // Unchanged files are part of the bundle too: prune keys on this set.
        produced.insert(name);
    }
    info!(
        "{} Unpacked {} master files from bundle ({} written, {} unchanged, {} skipped)",
        region_upper,
        produced.len(),
        written,
        unchanged,
        skipped
    );
    if produced.is_empty() {
        return Err(AppError::UpstreamData(
            "bundle contained no master files".to_string(),
        ));
    }
    Ok((version, produced))
}

/// Whether `path` is a regular file holding exactly `expected`. The size is
/// checked first; the bytes are compared in chunks so a large table is never
/// read into a second full buffer. Any error counts as "different".
fn same_file_contents(path: &Path, expected: &[u8]) -> bool {
    use std::io::Read;

    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() == expected.len() as u64 => {}
        _ => return false,
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut offset = 0usize;
    loop {
        match file.read(&mut buf) {
            Ok(0) => return offset == expected.len(),
            Ok(n) => {
                let end = offset + n;
                if end > expected.len() || buf[..n] != expected[offset..end] {
                    return false;
                }
                offset = end;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// What a syncer's publish pipeline writes to besides the directory.
struct SyncPublishing {
    master_db: Option<sea_orm::DatabaseConnection>,
    /// Files ingested at once when `master_db` is set.
    ingest_concurrency: usize,
    git_helper: Option<GitHelper>,
}

impl MasterSyncer {
    fn new(
        region: ServerRegion,
        server_config: &crate::config::ServerConfig,
        source: sekai_internal::InternalClient,
        publishing: SyncPublishing,
        version_state: Arc<VersionState>,
    ) -> Self {
        let publisher = MasterPublisher::new(PublisherConfig {
            target: PublishTarget {
                region,
                role: PublishRole::Syncer,
                master_dir: server_config.master_dir.clone(),
                version_path: server_config.version_path.clone(),
                version_state: version_state.clone(),
            },
            // The compact catalog exports (docs/compact-catalog-exports.md).
            exports: super::compact::exported_for(region),
            // Guards and protect list; no two-dump rule (the owner applied it).
            prune: PrunePolicy::from_config(server_config),
            db: publishing.master_db,
            ingest_concurrency: publishing.ingest_concurrency,
            git: publishing.git_helper,
            git_reconcile: true,
            // The registry fans out its own notices; a syncer notifies no one.
            notify_http: reqwest::Client::new(),
            notify: Vec::new(),
        });
        Self {
            region,
            master_dir: server_config.master_dir.clone(),
            version_path: server_config.version_path.clone(),
            source,
            compress_bundle: server_config.master_sync.compress_bundle,
            version_state,
            sync_lock: tokio::sync::Mutex::new(()),
            skipped_sync: AtomicBool::new(false),
            unpack_incomplete: AtomicBool::new(false),
            publisher,
        }
    }
}

/// Build the per-region syncers for every region that configures a
/// `master_sync.source_url`. `version_states` must be the same instances
/// handed to the scheduler and `AppState` (a served region's is its
/// client's), so version-file writers stay serialized and a served region's
/// headers follow the sync; a region missing there gets the region's shared
/// one ([`VersionState::shared`]).
///
/// The syncer never takes a client: whether the region is served here is its
/// version state's ([`VersionState::has_client`]). The registry builds its
/// syncers here, so this module's `crate::client` items are the version
/// identity only (`tests/module_boundaries.rs`).
pub fn build_syncers(
    config: &Config,
    master_db: Option<sea_orm::DatabaseConnection>,
    version_states: &HashMap<ServerRegion, Arc<VersionState>>,
) -> HashMap<ServerRegion, Arc<MasterSyncer>> {
    let proxy = if config.proxy.is_empty() {
        None
    } else {
        Some(config.proxy.clone())
    };
    let git_helper = if config.git.enabled {
        Some(GitHelper::new(&config.git, proxy))
    } else {
        None
    };
    // Dedicated client: no total timeout (bundles can be large over WAN), but
    // connect/read timeouts so a dead peer still fails fast.
    let http = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(60))
        .tcp_keepalive(Duration::from_secs(60))
        .build()
        .unwrap_or_default();

    let mut syncers = HashMap::new();
    for (region, server_config) in &config.servers {
        let sync = &server_config.master_sync;
        if sync.source_url.is_empty() {
            continue;
        }
        if server_config.master_dir.is_empty() || server_config.version_path.is_empty() {
            warn!(
                "{} master_sync.source_url set but master_dir/version_path missing; sync disabled",
                region.as_str().to_uppercase()
            );
            continue;
        }
        let version_state = version_states
            .get(region)
            .cloned()
            .unwrap_or_else(|| VersionState::shared(*region, server_config));
        syncers.insert(
            *region,
            Arc::new(MasterSyncer::new(
                *region,
                server_config,
                sekai_internal::InternalClient::new(
                    http.clone(),
                    &sync.source_url,
                    &sync.source_token,
                ),
                SyncPublishing {
                    master_db: master_db.clone(),
                    ingest_concurrency: config.master_database.ingest_concurrency,
                    git_helper: git_helper.clone(),
                },
                version_state,
            )),
        );
    }
    syncers
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{Response, Uri};
    use axum::Router;

    use super::*;
    use crate::client::SekaiClient;

    #[derive(Clone)]
    struct SyncReply {
        version: Vec<u8>,
        bundle: Vec<u8>,
    }

    async fn sync_handler(State(reply): State<SyncReply>, uri: Uri) -> Response<Body> {
        let (content_type, body) = if uri.path().ends_with("/version") {
            ("application/json", reply.version)
        } else {
            ("application/x-tar", reply.bundle)
        };
        Response::builder()
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap()
    }

    async fn spawn_sync_source(reply: SyncReply) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().fallback(sync_handler).with_state(reply);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), task)
    }

    fn bundle_bytes(root: &Path, version: &VersionInfo) -> Vec<u8> {
        bundle_of(root, version, &[("cards.json", "[{\"id\":1}]")])
    }

    fn bundle_of(root: &Path, version: &VersionInfo, files: &[(&str, &str)]) -> Vec<u8> {
        let source = root.join("bundle-source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join(BUNDLE_VERSION_ENTRY),
            sonic_rs::to_string(version).unwrap(),
        )
        .unwrap();
        let tar_path = root.join("bundle.tar");
        let file = std::fs::File::create(&tar_path).unwrap();
        let mut builder = tar::Builder::new(file);
        for (name, contents) in files {
            std::fs::write(source.join(name), contents).unwrap();
            builder
                .append_path_with_name(source.join(name), name)
                .unwrap();
        }
        builder
            .append_path_with_name(source.join(BUNDLE_VERSION_ENTRY), BUNDLE_VERSION_ENTRY)
            .unwrap();
        builder.finish().unwrap();
        std::fs::read(tar_path).unwrap()
    }

    fn version(data: &str, cdn: i32) -> VersionInfo {
        VersionInfo {
            data_version: data.to_string(),
            cdn_version: cdn,
            ..Default::default()
        }
    }

    #[test]
    fn need_sync_on_data_version_difference_or_newer_cdn() {
        assert!(need_sync(&version("2.0.0.1", 0), &version("1.0.0.1", 0)));
        // Owner is authoritative: any difference counts, not just "newer".
        assert!(need_sync(&version("1.0.0.1", 0), &version("2.0.0.1", 0)));
        assert!(need_sync(&version("1.0.0.1", 5), &version("1.0.0.1", 4)));
        assert!(!need_sync(&version("1.0.0.1", 4), &version("1.0.0.1", 4)));
        // Empty remote dataVersion alone must not trigger a pull.
        assert!(!need_sync(&version("", 0), &version("1.0.0.1", 0)));
    }

    #[test]
    fn unpack_rejects_unsafe_entries_and_reads_version() {
        let dir = std::env::temp_dir().join(format!("haruki_sync_test_{}", uuid::Uuid::new_v4()));
        let src = dir.join("src");
        let out = dir.join("out");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&out).unwrap();

        let tar_path = dir.join("bundle.tar");
        {
            let file = std::fs::File::create(&tar_path).unwrap();
            let mut b = tar::Builder::new(file);
            let add = |b: &mut tar::Builder<std::fs::File>, name: &str, data: &[u8]| {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o600);
                header.set_cksum();
                b.append_data(&mut header, name, data).unwrap();
            };
            add(&mut b, "events.json", br#"[{"id":1}]"#);
            add(&mut b, "cards.json", br#"[]"#);
            // The tar crate itself refuses ".." components at build time, so a
            // nested path stands in for "any entry that is not a bare filename".
            add(&mut b, "nested/escape.json", b"{}");
            add(&mut b, "not_json.txt", b"x");
            add(
                &mut b,
                BUNDLE_VERSION_ENTRY,
                br#"{"appVersion":"1.0.0","appHash":"h","dataVersion":"9.9.9.9","assetVersion":"1","assetHash":"","cdnVersion":7}"#,
            );
            b.finish().unwrap();
        }

        let (version, produced) = unpack_master_tar(&tar_path, &out, "TEST").unwrap();
        assert_eq!(version.unwrap().data_version, "9.9.9.9");
        let mut produced: Vec<_> = produced.into_iter().collect();
        produced.sort();
        assert_eq!(produced, ["cards.json", "events.json"]);
        assert!(out.join("events.json").exists());
        assert!(out.join("cards.json").exists());
        assert!(!out.join("escape.json").exists());
        assert!(!out.join("nested").exists());
        assert!(!out.join("not_json.txt").exists());
        // No stray temp files left behind.
        let leftovers: Vec<_> = std::fs::read_dir(&out)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unpack_fails_on_bundle_with_no_master_files() {
        let dir = std::env::temp_dir().join(format!("haruki_sync_empty_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let tar_path = dir.join("empty.tar");
        {
            let file = std::fs::File::create(&tar_path).unwrap();
            let mut b = tar::Builder::new(file);
            b.finish().unwrap();
        }
        let err = unpack_master_tar(&tar_path, &dir, "TEST").unwrap_err();
        assert!(matches!(err, AppError::UpstreamData(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unpack_keeps_unchanged_files_and_rewrites_changed_ones() {
        use std::os::unix::fs::MetadataExt;

        let dir = std::env::temp_dir().join(format!("haruki_sync_keep_{}", uuid::Uuid::new_v4()));
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let seed = |name: &str, data: &[u8]| {
            let path = out.join(name);
            std::fs::write(&path, data).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        let stat = |name: &str| {
            let meta = std::fs::metadata(out.join(name)).unwrap();
            (meta.modified().unwrap(), meta.ino())
        };
        seed("same.json", b"[1,2,3]");
        seed("resized.json", b"[1]");
        seed("edited.json", b"[1,2,3]");
        seed("target.json", b"[7]");
        std::os::unix::fs::symlink(out.join("target.json"), out.join("linked.json")).unwrap();
        let same_before = stat("same.json");

        let tar_path = dir.join("bundle.tar");
        let entries: [(&str, &[u8]); 5] = [
            ("same.json", b"[1,2,3]"),
            ("resized.json", b"[1,2]"),
            // Same size, different bytes.
            ("edited.json", b"[4,5,6]"),
            ("fresh.json", b"[]"),
            // Same bytes as the symlink's target: replaced by a regular file.
            ("linked.json", b"[7]"),
        ];
        std::fs::write(&tar_path, tar_of(&entries)).unwrap();
        let (_, produced) = unpack_master_tar(&tar_path, &out, "TEST").unwrap();
        let mut produced: Vec<_> = produced.into_iter().collect();
        produced.sort();
        assert_eq!(
            produced,
            [
                "edited.json",
                "fresh.json",
                "linked.json",
                "resized.json",
                "same.json"
            ]
        );
        assert_eq!(
            stat("same.json"),
            same_before,
            "unchanged file was rewritten"
        );
        for (name, data) in entries {
            assert_eq!(std::fs::read(out.join(name)).unwrap(), data, "{name}");
        }
        for name in ["resized.json", "edited.json"] {
            assert_ne!(stat(name).0, old, "{name} kept its old mtime");
        }
        assert!(!std::fs::symlink_metadata(out.join("linked.json"))
            .unwrap()
            .file_type()
            .is_symlink());

        // Unpacking the same bundle again writes nothing, and is not an error.
        let names: Vec<&str> = entries.iter().map(|(n, _)| *n).collect();
        let before: Vec<_> = names.iter().map(|n| stat(n)).collect();
        let (_, produced) = unpack_master_tar(&tar_path, &out, "TEST").unwrap();
        assert_eq!(produced.len(), entries.len());
        let after: Vec<_> = names.iter().map(|n| stat(n)).collect();
        assert_eq!(before, after);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn bundle_compression_follows_the_config() {
        use tower_http::compression::CompressionLayer;

        let root = std::env::temp_dir().join(format!("haruki_sync_enc_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let seen = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let table = "[".to_string() + &"{\"id\":1},".repeat(500) + "{}]";
        let bundle = tar_of(&[("cards.json", table.as_bytes())]);
        let app = Router::new()
            .fallback({
                let seen = seen.clone();
                move |headers: axum::http::HeaderMap| {
                    let seen = seen.clone();
                    let bundle = bundle.clone();
                    async move {
                        seen.lock().push(
                            headers
                                .get("accept-encoding")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string(),
                        );
                        Response::builder()
                            .header("content-type", "application/x-tar")
                            .body(Body::from(bundle))
                            .unwrap()
                    }
                }
            })
            // What the owner's router does with the bundle response.
            .layer(CompressionLayer::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        for compress in [true, false] {
            let mut config: Config = serde_yaml::from_str("backend: {}").unwrap();
            let mut server_config: crate::config::ServerConfig =
                serde_yaml::from_str("{}").unwrap();
            let master = root.join(format!("master-{compress}"));
            server_config.master_dir = master.to_string_lossy().into_owned();
            server_config.version_path = root.join("version.json").to_string_lossy().into_owned();
            server_config.master_sync.source_url = url.clone();
            server_config.master_sync.compress_bundle = compress;
            config.servers.insert(ServerRegion::Kr, server_config);
            let syncers = build_syncers(&config, None, &HashMap::new());
            let (_, produced) = syncers[&ServerRegion::Kr].pull_and_unpack().await.unwrap();
            assert_eq!(produced.len(), 1);
            assert_eq!(
                std::fs::read_to_string(master.join("cards.json")).unwrap(),
                table
            );
            let accept = seen.lock().last().cloned().unwrap();
            if compress {
                assert!(accept.contains("zstd"), "{accept}");
            } else {
                assert_eq!(accept, "identity");
            }
        }
        // Absent from the YAML, the option keeps compression on.
        let parsed: crate::config::ServerConfig =
            serde_yaml::from_str("master_sync: {source_url: x}").unwrap();
        assert!(parsed.master_sync.compress_bundle);
        assert!(crate::config::MasterSyncConfig::default().compress_bundle);
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn sync_once_downloads_bundle_persists_version_and_skips_when_current() {
        let root = std::env::temp_dir().join(format!("haruki_sync_e2e_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let remote = VersionInfo {
            app_version: "6.0.1".to_string(),
            app_hash: "hash".to_string(),
            data_version: "2.0.0.1".to_string(),
            asset_version: "2.0.0.1".to_string(),
            asset_hash: "asset".to_string(),
            cdn_version: 2,
        };
        let (url, server) = spawn_sync_source(SyncReply {
            version: sonic_rs::to_string(&remote).unwrap().into_bytes(),
            bundle: bundle_bytes(&root, &remote),
        })
        .await;

        let mut config: Config = serde_yaml::from_str("backend: {}").unwrap();
        let mut server_config: crate::config::ServerConfig = serde_yaml::from_str("{}").unwrap();
        server_config.master_dir = root.join("master").to_string_lossy().into_owned();
        server_config.version_path = root.join("version.json").to_string_lossy().into_owned();
        // A stale local app identity must be replaced by the owner's.
        std::fs::write(
            root.join("version.json"),
            r#"{"appVersion":"0.0.1","appHash":"stale","dataVersion":"1.0.0.0"}"#,
        )
        .unwrap();
        server_config.master_sync.source_url = url;
        server_config.master_sync.source_token = "token".to_string();
        config.servers.insert(ServerRegion::Cn, server_config);
        let syncers = build_syncers(&config, None, &HashMap::new());
        let syncer = syncers.get(&ServerRegion::Cn).unwrap();

        assert!(syncer.sync_once().await.unwrap());
        assert!(root.join("master/cards.json").exists());
        let local = syncer.load_local_version().await;
        assert_eq!(local.data_version, "2.0.0.1");
        assert_eq!(local.cdn_version, 2);
        // The owner's app version is kept as is (the patch pin is opt-in).
        assert_eq!(local.app_version, "6.0.1");
        assert_eq!(local.app_hash, "hash");
        assert!(!syncer.sync_once().await.unwrap());

        let guard = syncer.sync_lock.lock().await;
        assert!(!syncer.sync_once().await.unwrap());
        drop(guard);
        // Without a git helper nothing is pushed or recorded.
        assert!(syncer.git_state().is_none(), "no push attempted");
        assert!(!syncer.git_push_pending());
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A syncer on a node that also serves the region puts the synced data
    /// and asset versions into the live request headers, as the producer
    /// does, even when the app identity is unchanged. Only updating the
    /// in-memory version left every call on the old data version.
    #[tokio::test]
    async fn sync_applies_new_data_versions_to_the_local_clients_headers() {
        let root =
            std::env::temp_dir().join(format!("haruki_sync_headers_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let remote = VersionInfo {
            app_version: "6.0.1".to_string(),
            app_hash: "hash".to_string(),
            data_version: "2.0.0.1".to_string(),
            asset_version: "2.0.0.2".to_string(),
            asset_hash: "asset".to_string(),
            cdn_version: 2,
        };
        let local = VersionInfo {
            data_version: "1.0.0.0".to_string(),
            asset_version: "1.0.0.0".to_string(),
            cdn_version: 1,
            ..remote.clone()
        };
        std::fs::write(
            root.join("version.json"),
            sonic_rs::to_string(&local).unwrap(),
        )
        .unwrap();
        let (url, server) = spawn_sync_source(SyncReply {
            version: sonic_rs::to_string(&remote).unwrap().into_bytes(),
            bundle: bundle_bytes(&root, &remote),
        })
        .await;

        let mut config: Config = serde_yaml::from_str("backend: {}").unwrap();
        let mut server_config: crate::config::ServerConfig = serde_yaml::from_str("{}").unwrap();
        server_config.master_dir = root.join("master").to_string_lossy().into_owned();
        server_config.version_path = root.join("version.json").to_string_lossy().into_owned();
        server_config.aes_key_hex = "00".repeat(16);
        server_config.aes_iv_hex = "00".repeat(16);
        let client = Arc::new(
            SekaiClient::new(
                ServerRegion::Cn,
                server_config.clone(),
                None,
                None,
                SekaiClient::build_http_client(None).unwrap(),
                None,
            )
            .await
            .unwrap(),
        );
        // What `init` leaves behind: the file's state applied to the headers.
        client
            .version_state()
            .apply(VersionEvent::FileReread(local.clone()))
            .await
            .unwrap();
        server_config.master_sync.source_url = url;
        config.servers.insert(ServerRegion::Cn, server_config);
        let states = HashMap::from([(ServerRegion::Cn, client.version_state().clone())]);
        assert!(
            states[&ServerRegion::Cn].has_client(),
            "the served region's state"
        );
        assert!(
            !VersionState::for_server(ServerRegion::Cn, &config.servers[&ServerRegion::Cn])
                .has_client()
        );
        let syncer = build_syncers(&config, None, &states)
            .remove(&ServerRegion::Cn)
            .unwrap();

        assert!(syncer.sync_once().await.unwrap());
        let header = |name: &str| client.wire_header(name);
        assert_eq!(header("X-Data-Version").as_deref(), Some("2.0.0.1"));
        assert_eq!(header("X-Asset-Version").as_deref(), Some("2.0.0.2"));
        assert_eq!(header("X-App-Version").as_deref(), Some("6.0.1"));
        assert_eq!(client.version().data_version, "2.0.0.1");
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn restarted_syncer_recovers_committed_and_dirty_mirrors_at_current_version() {
        fn git(repo: &Path, args: &[&str]) -> String {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        }

        fn syncer(config: &Config) -> Arc<MasterSyncer> {
            build_syncers(config, None, &HashMap::new())
                .remove(&ServerRegion::Cn)
                .unwrap()
        }

        let root = std::env::temp_dir().join(format!("haruki_sync_git_{}", uuid::Uuid::new_v4()));
        let work = root.join("work");
        let remote = root.join("remote.git");
        let offline = root.join("offline.git");
        std::fs::create_dir_all(work.join("master")).unwrap();
        git(&root, &["init", "--bare", "-b", "main", "remote.git"]);
        git(&work, &["init", "-b", "main"]);
        git(
            &work,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        std::fs::write(work.join("master/cards.json"), "[]").unwrap();
        std::fs::write(
            work.join("version.json"),
            sonic_rs::to_vec(&version("1", 0)).unwrap(),
        )
        .unwrap();

        let mut config: Config = serde_yaml::from_str("backend: {}").unwrap();
        config.git.enabled = true;
        config.git.username = "test".into();
        config.git.email = "test@example.test".into();
        let helper = GitHelper::new(&config.git, None);
        helper.push_changes(work.to_str().unwrap(), "1").unwrap();
        let old_head = git(&remote, &["rev-parse", "main"]);
        let current = version("2", 0);
        let (url, source) = spawn_sync_source(SyncReply {
            version: sonic_rs::to_vec(&current).unwrap(),
            bundle: bundle_bytes(&root, &current),
        })
        .await;
        let mut settings: crate::config::ServerConfig = serde_yaml::from_str("{}").unwrap();
        settings.master_dir = work.join("master").to_string_lossy().into_owned();
        settings.version_path = work.join("version.json").to_string_lossy().into_owned();
        settings.master_sync.source_url = url;
        config.servers.insert(ServerRegion::Cn, settings);

        // The bundle and version are saved, and a commit is created, but its
        // push fails. The next process has only the repository to recover from.
        std::fs::rename(&remote, &offline).unwrap();
        let first = syncer(&config);
        assert!(first.sync_once().await.unwrap());
        assert!(first.git_push_pending());
        assert!(!first.git_state().unwrap().ok);
        assert_eq!(first.load_local_version().await.data_version, "2");
        let pending_head = git(&work, &["rev-parse", "HEAD"]);
        assert_ne!(pending_head, old_head);
        assert!(git(&work, &["status", "--porcelain"]).is_empty());
        drop(first);
        source.abort();

        // A same-version retry must not request a bundle: this source would
        // return an invalid archive if the restart tried to download it again.
        let (url, source) = spawn_sync_source(SyncReply {
            version: sonic_rs::to_vec(&current).unwrap(),
            bundle: Vec::new(),
        })
        .await;
        config
            .servers
            .get_mut(&ServerRegion::Cn)
            .unwrap()
            .master_sync
            .source_url = url;
        let restarted = syncer(&config);
        assert!(restarted.git_state().is_none());
        assert!(restarted.git_push_pending());
        assert!(!restarted.sync_once().await.unwrap());
        assert!(!restarted.git_state().unwrap().ok, "offline is not healthy");
        std::fs::rename(&offline, &remote).unwrap();
        // The failed reconcile backs off: the next tick does not push yet.
        assert!(!restarted.sync_once().await.unwrap());
        assert!(!restarted.git_state().unwrap().ok);
        assert_eq!(restarted.publisher.git_failures(), 1);
        restarted.publisher.expire_git_backoff();
        assert!(!restarted.sync_once().await.unwrap());
        assert!(restarted.git_state().unwrap().ok);
        assert!(!restarted.git_push_pending());
        assert_eq!(git(&remote, &["rev-parse", "main"]), pending_head);
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), pending_head);

        // Already delivered mirrors are checked once after restart without
        // creating another commit or doing network git on every later tick.
        let clean = syncer(&config);
        assert!(!clean.sync_once().await.unwrap());
        assert!(!clean.git_push_pending());
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), pending_head);
        std::fs::rename(&remote, &offline).unwrap();
        assert!(!clean.sync_once().await.unwrap());
        assert!(clean.git_state().unwrap().ok);
        std::fs::rename(&offline, &remote).unwrap();

        // A crash before the commit is recoverable too: the version may already
        // be current while the updated master files are still uncommitted.
        std::fs::write(work.join("master/cards.json"), "[{\"id\":2}]").unwrap();
        let dirty = syncer(&config);
        assert!(!dirty.sync_once().await.unwrap());
        assert!(!dirty.git_push_pending());
        assert_ne!(git(&work, &["rev-parse", "HEAD"]), pending_head);
        assert_eq!(
            git(&remote, &["show", "main:master/cards.json"]),
            "[{\"id\":2}]"
        );
        assert!(git(&work, &["status", "--porcelain"]).is_empty());
        source.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn exports_survive_sync_and_backfill_without_a_version_change() {
        let files = [
            ("cards.json", "[{\"id\":1}]"),
            ("gachas.json", "[{\"id\":2}]"),
            ("costume3ds.json", "[{\"id\":3},{\"id\":4,\"name\":\"x\"}]"),
        ];
        let exports = [
            "compactCards.json",
            "compactCostume3ds.json",
            "compactGachas.json",
        ];
        for region in [ServerRegion::Jp, ServerRegion::En, ServerRegion::Tw] {
            let root =
                std::env::temp_dir().join(format!("haruki_compact_sync_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let remote = version("2.0.0.1", 0);
            let (url, server) = spawn_sync_source(SyncReply {
                version: sonic_rs::to_vec(&remote).unwrap(),
                bundle: bundle_of(&root, &remote, &files),
            })
            .await;
            let mut config: Config = serde_yaml::from_str("backend: {}").unwrap();
            let mut settings: crate::config::ServerConfig = serde_yaml::from_str("{}").unwrap();
            settings.master_dir = root.join("master").to_string_lossy().into_owned();
            settings.version_path = root.join("version.json").to_string_lossy().into_owned();
            settings.master_sync.source_url = url;
            config.servers.insert(region, settings);
            let syncers = build_syncers(&config, None, &HashMap::new());
            let syncer = &syncers[&region];
            let exported = || {
                let mut names = std::fs::read_dir(root.join("master"))
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .filter(|name| !files.iter().any(|(file, _)| file == name))
                    .collect::<Vec<_>>();
                names.sort();
                names
            };
            assert!(syncer.sync_once().await.unwrap());
            assert!(!syncer.sync_once().await.unwrap());
            if region == ServerRegion::Tw {
                assert!(exported().is_empty(), "{:?}", exported());
            } else {
                assert_eq!(exported(), exports);
                for export in exports {
                    std::fs::remove_file(root.join("master").join(export)).unwrap();
                    assert!(
                        syncer.sync_once().await.unwrap(),
                        "backfill triggers publication"
                    );
                    assert_eq!(exported(), exports);
                }
                assert!(!syncer.sync_once().await.unwrap());
                // Re-pull the same source files: pruning must retain derived exports.
                std::fs::remove_file(root.join("version.json")).unwrap();
                assert!(syncer.sync_once().await.unwrap());
                assert_eq!(exported(), exports);
            }
            server.abort();
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn syncer_follows_the_owner_app_identity_forward_only() {
        let root = std::env::temp_dir().join(format!("haruki_sync_app_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("version.json"),
            r#"{"appVersion":"6.5.0","appHash":"local","dataVersion":"1.0.0.0"}"#,
        )
        .unwrap();
        let owner = |app_version: &str, app_hash: &str| VersionInfo {
            app_version: app_version.to_string(),
            app_hash: app_hash.to_string(),
            data_version: "2.0.0.1".to_string(),
            asset_version: "2.0.0.1".to_string(),
            asset_hash: String::new(),
            cdn_version: 2,
        };
        let syncer_for = |url: String| {
            let mut config: Config = serde_yaml::from_str("backend: {}").unwrap();
            let mut server_config: crate::config::ServerConfig =
                serde_yaml::from_str("{}").unwrap();
            server_config.master_dir = root.join("master").to_string_lossy().into_owned();
            server_config.version_path = root.join("version.json").to_string_lossy().into_owned();
            server_config.master_sync.source_url = url;
            config.servers.insert(ServerRegion::Tw, server_config);
            build_syncers(&config, None, &HashMap::new())
                .remove(&ServerRegion::Tw)
                .unwrap()
        };
        let serve = |version: VersionInfo| {
            let bundle = bundle_bytes(&root, &version);
            spawn_sync_source(SyncReply {
                version: sonic_rs::to_string(&version).unwrap().into_bytes(),
                bundle,
            })
        };

        // A bundle from an owner that has not received the push yet brings
        // new master data but keeps this node's newer app identity.
        let (url, server) = serve(owner("6.4.0", "stale")).await;
        let syncer = syncer_for(url);
        assert!(syncer.sync_once().await.unwrap());
        let local = syncer.load_local_version().await;
        assert_eq!(local.data_version, "2.0.0.1");
        assert_eq!(
            (local.app_version.as_str(), local.app_hash.as_str()),
            ("6.5.0", "local")
        );
        server.abort();

        // The owner moves forward without new master data: followed at once,
        // no bundle pulled.
        let (url, server) = serve(owner("6.6.0", "pushed")).await;
        let syncer = syncer_for(url);
        assert!(!syncer.sync_once().await.unwrap());
        let local = syncer.load_local_version().await;
        assert_eq!(
            (local.app_version.as_str(), local.app_hash.as_str()),
            ("6.6.0", "pushed")
        );
        assert_eq!(local.data_version, "2.0.0.1");
        server.abort();

        // An authoritative store (the registry's own override) may go back.
        let app = AppIdentity {
            app_version: "6.5.5".to_string(),
            app_hash: "fixed".to_string(),
        };
        assert!(syncer.store_app_identity(&app).await.unwrap());
        let local = syncer.load_local_version().await;
        assert_eq!(
            (local.app_version.as_str(), local.app_hash.as_str()),
            ("6.5.5", "fixed")
        );
        // Storing the same identity again changes nothing.
        assert!(!syncer.store_app_identity(&app).await.unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn tar_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            builder.append_data(&mut header, name, *data).unwrap();
        }
        builder.into_inner().unwrap()
    }

    #[tokio::test]
    async fn sync_prunes_files_missing_from_a_complete_bundle_only() {
        let root = std::env::temp_dir().join(format!("haruki_sync_prune_{}", uuid::Uuid::new_v4()));
        let master = root.join("master");
        std::fs::create_dir_all(&master).unwrap();
        std::fs::write(master.join("dropped.json"), "[]").unwrap();
        // Protected: kept even though the owner's bundle lacks it.
        std::fs::write(master.join("events.json"), "[]").unwrap();
        let v2 = sonic_rs::to_string(&version("2.0.0.1", 0)).unwrap();
        let bundle_version = v2.as_bytes();
        let tables: Vec<(String, &[u8])> = "abcdefgh"
            .chars()
            .map(|c| (format!("{c}.json"), b"[]" as &[u8]))
            .collect();
        let tables: Vec<(&str, &[u8])> = tables.iter().map(|(n, d)| (n.as_str(), *d)).collect();
        let mut full_entries = tables.clone();
        full_entries.push((BUNDLE_VERSION_ENTRY, bundle_version));
        let full = tar_of(&full_entries);
        let (url, server) = spawn_sync_source(SyncReply {
            version: bundle_version.to_vec(),
            bundle: full,
        })
        .await;
        let mut config: Config = serde_yaml::from_str("backend: {}").unwrap();
        let mut server_config: crate::config::ServerConfig = serde_yaml::from_str("{}").unwrap();
        server_config.master_dir = master.to_string_lossy().into_owned();
        server_config.version_path = root.join("version.json").to_string_lossy().into_owned();
        server_config.master_sync.source_url = url;
        config
            .servers
            .insert(ServerRegion::Jp, server_config.clone());
        let syncers = build_syncers(&config, None, &HashMap::new());
        assert!(syncers[&ServerRegion::Jp].sync_once().await.unwrap());
        assert!(!master.join("dropped.json").exists());
        assert!(master.join("events.json").exists());
        assert!(master.join("d.json").exists());
        server.abort();

        // A bundle that fails to unpack leaves every file in place.
        std::fs::write(master.join("dropped.json"), "[]").unwrap();
        let (url, server) = spawn_sync_source(SyncReply {
            version: sonic_rs::to_string(&version("3.0.0.1", 0))
                .unwrap()
                .into_bytes(),
            bundle: b"definitely not a tar archive".to_vec(),
        })
        .await;
        server_config.master_sync.source_url = url;
        config
            .servers
            .insert(ServerRegion::Jp, server_config.clone());
        let syncers = build_syncers(&config, None, &HashMap::new());
        assert!(syncers[&ServerRegion::Jp].sync_once().await.is_err());
        assert!(master.join("dropped.json").exists());
        server.abort();

        // The cap applies to the syncer too: over it, nothing is deleted.
        let (url, server) = spawn_sync_source(SyncReply {
            version: sonic_rs::to_string(&version("4.0.0.1", 0))
                .unwrap()
                .into_bytes(),
            bundle: tar_of(&tables),
        })
        .await;
        server_config.master_sync.source_url = url;
        server_config.prune_max_files = 0;
        config
            .servers
            .insert(ServerRegion::Jp, server_config.clone());
        let syncers = build_syncers(&config, None, &HashMap::new());
        assert!(syncers[&ServerRegion::Jp].sync_once().await.unwrap());
        assert!(master.join("dropped.json").exists());
        server.abort();

        // A bundle whose files are all unchanged still prunes what it lacks,
        // and leaves the unchanged files (and their mtimes) alone.
        let kept = std::fs::metadata(master.join("a.json"))
            .unwrap()
            .modified()
            .unwrap();
        let (url, server) = spawn_sync_source(SyncReply {
            version: sonic_rs::to_string(&version("4.5.0.1", 0))
                .unwrap()
                .into_bytes(),
            bundle: tar_of(&tables),
        })
        .await;
        server_config.master_sync.source_url = url;
        server_config.prune_max_files = 10;
        config
            .servers
            .insert(ServerRegion::Jp, server_config.clone());
        let syncers = build_syncers(&config, None, &HashMap::new());
        assert!(syncers[&ServerRegion::Jp].sync_once().await.unwrap());
        assert!(!master.join("dropped.json").exists());
        assert!(master.join("events.json").exists());
        assert_eq!(
            std::fs::metadata(master.join("a.json"))
                .unwrap()
                .modified()
                .unwrap(),
            kept
        );
        server.abort();

        // `prune_stale: false` keeps files a complete bundle no longer carries.
        std::fs::write(master.join("dropped.json"), "[]").unwrap();
        let (url, server) = spawn_sync_source(SyncReply {
            version: sonic_rs::to_string(&version("5.0.0.1", 0))
                .unwrap()
                .into_bytes(),
            bundle: tar_of(&tables),
        })
        .await;
        server_config.master_sync.source_url = url;
        server_config.prune_max_files = 10;
        server_config.prune_stale = false;
        config.servers.insert(ServerRegion::Jp, server_config);
        let syncers = build_syncers(&config, None, &HashMap::new());
        assert!(syncers[&ServerRegion::Jp].sync_once().await.unwrap());
        assert!(master.join("dropped.json").exists());
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    // The owner answers its error envelope (here: it cannot read its version
    // file, and has no master directory for the bundle). The syncer reports
    // the owner's error instead of a "missing field appVersion" decode
    // failure, and never treats the envelope as a tar.
    #[tokio::test]
    async fn owner_error_envelopes_are_reported_not_decoded() {
        let root = std::env::temp_dir().join(format!("haruki_sync_env_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let owner = axum::Router::new().fallback(|uri: Uri| async move {
            let message = if uri.path().ends_with("/version") {
                r#"{"ok":false,"kind":"io","message":"IO error: version file: gone"}"#
            } else {
                r#"{"ok":false,"kind":"not_found","message":"Not found: master_dir not configured"}"#
            };
            ([("content-type", "application/json")], message)
        });
        let url = crate::test_support::serve(owner).await;
        let mut config: Config = serde_yaml::from_str("backend: {}").unwrap();
        let mut server_config: crate::config::ServerConfig = serde_yaml::from_str("{}").unwrap();
        server_config.master_dir = root.join("master").to_string_lossy().into_owned();
        server_config.version_path = root.join("version.json").to_string_lossy().into_owned();
        server_config.master_sync.source_url = url;
        config.servers.insert(ServerRegion::Jp, server_config);
        let syncers = build_syncers(&config, None, &HashMap::new());
        let syncer = &syncers[&ServerRegion::Jp];
        match syncer.fetch_remote_version().await {
            Err(AppError::NetworkError(message)) => assert_eq!(
                message,
                "sync source version endpoint reported io: IO error: version file: gone"
            ),
            other => panic!("{other:?}"),
        }
        match syncer.pull_and_unpack().await {
            Err(AppError::NetworkError(message)) => assert_eq!(
                message,
                "sync source bundle endpoint reported not_found: Not found: master_dir not configured"
            ),
            other => panic!("{:?}", other.map(|(v, files)| (v.is_some(), files))),
        }
        assert!(!root.join("master").exists(), "nothing unpacked");

        // A whole cycle fails at the owner's version, and says so.
        use crate::telemetry::{names, testing};
        let capture = testing::capture();
        assert!(syncer.sync_once().await.is_err());
        let jp = ("region", "jp");
        assert_eq!(
            capture.counter(names::MASTER_SYNCS, &[jp, ("result", "failed")]),
            1
        );
        assert_eq!(
            capture.counter(
                names::MASTER_SYNC_FAILURES,
                &[jp, ("step", "owner_version")]
            ),
            1
        );
        // A cycle that finds another one running is folded into it.
        let paused = syncer.try_pause().unwrap();
        assert!(!syncer.sync_once().await.unwrap());
        drop(paused);
        assert!(syncer.take_skipped_sync());
        assert_eq!(
            capture.counter(names::MASTER_SYNCS, &[jp, ("result", "skipped")]),
            1
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn syncer_builder_filters_incomplete_configuration() {
        let root = std::env::temp_dir().join(format!("haruki_sync_build_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut config: Config = serde_yaml::from_str("backend: {}").unwrap();
        let empty: crate::config::ServerConfig = serde_yaml::from_str("{}").unwrap();
        config.servers.insert(ServerRegion::Jp, empty);
        let mut incomplete: crate::config::ServerConfig = serde_yaml::from_str("{}").unwrap();
        incomplete.master_sync.source_url = "http://127.0.0.1:1".to_string();
        config.servers.insert(ServerRegion::Tw, incomplete);
        assert!(build_syncers(&config, None, &HashMap::new()).is_empty());

        let mut settings: crate::config::ServerConfig = serde_yaml::from_str("{}").unwrap();
        settings.master_dir = root.join("master").to_string_lossy().into_owned();
        settings.version_path = root.join("missing.json").to_string_lossy().into_owned();
        let syncer = MasterSyncer::new(
            ServerRegion::Jp,
            &settings,
            sekai_internal::InternalClient::new(reqwest::Client::new(), "http://127.0.0.1:1", ""),
            SyncPublishing {
                master_db: None,
                ingest_concurrency: crate::ingest_engine::DEFAULT_INGEST_CONCURRENCY,
                git_helper: None,
            },
            Arc::new(VersionState::new(
                ServerRegion::Jp,
                &root.join("missing.json").to_string_lossy(),
                false,
            )),
        );
        assert_eq!(syncer.load_local_version().await.data_version, "");
        assert!(syncer.fetch_remote_version().await.is_err());
        assert!(syncer.pull_and_unpack().await.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
