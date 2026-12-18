//! Which Nuverse schema bundle a region restores with, and whether it is
//! behind the region's data (docs/nuverse-schema-guide.md).
//!
//! - `servers.<region>.nuverse_schema_bundle_path` naming a file: that bundle,
//!   for the life of the process, exactly as before. Its version is the
//!   `gameVersion` of a `manifest.json` that names its sha256: the one next
//!   to it, else one of a set in its own directory or in the committed
//!   `Data/structures` (so the legacy root copy is 6.0.0 and a renamed copy
//!   is the set it came from); with none the version is unknown and
//!   staleness is not judged
//! - The path naming a directory, or `nuverse_schema_bundles_dir` set (which
//!   wins): a bundle *set* is chosen from the directory's subdirectories
//!   (`<dir>/<any name>/manifest.json` + `nuverse_schema_bundle.json`, the
//!   layout of `Data/structures/<game-version>/`) by the major.minor of the
//!   region's data version (the newest set while it is unknown), see
//!   [`select_bundle`]; a set that cannot be loaded is passed over for the
//!   next. When the version the region sends moves to another major.minor
//!   the directory is scanned again and the choice redone
//!   ([`RegionSchema::store_for_response`]; callers meanwhile wait for it);
//!   a failed or second-best choice (an unknown version's too) is retried a
//!   minute later. A response is restored with the set for the version its
//!   request was sent with, and a master being produced with the set for
//!   its own version, neither moving the region's choice
//!   ([`RegionSchema::store_for_master`])
//! - Stale: the bundle's `gameVersion` major.minor is below the data version
//!   the region sends. It is a warning (once per change) and
//!   `haruki_sekai_nuverse_schema_stale`, never an error: a stale bundle
//!   mislabels what moved, an absent one restores nothing
//!
//! Regions on the same bundle file share one loaded store.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde::Deserialize;
use sha2::Digest as _;
use tracing::{error, info, warn};

use super::nuverse_schema::NuverseSchemaStore;
use super::protocol;
use crate::config::{ServerConfig, ServerRegion};
use crate::error::AppError;

/// The manifest of a bundle set.
pub const MANIFEST_FILE: &str = "manifest.json";
/// The runtime bundle of a bundle set.
pub const BUNDLE_FILE: &str = "nuverse_schema_bundle.json";
/// How long a failed reselection waits before it is tried again.
const RESELECT_RETRY: Duration = Duration::from_secs(60);

/// `manifest.json` of a bundle set (written by the generator).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BundleManifest {
    /// The client version the set was generated from.
    #[serde(rename = "gameVersion")]
    pub game_version: String,
    /// The region whose client it was generated from (`cn`, ...).
    #[serde(rename = "sourceRegion", default)]
    pub source_region: String,
    #[serde(default)]
    pub provenance: String,
    /// File name -> SHA-256 (hex) of each file of the set.
    #[serde(default)]
    pub sha256: BTreeMap<String, String>,
}

impl BundleManifest {
    fn read(path: &Path) -> Result<Self, String> {
        let data = std::fs::read(path).map_err(|e| e.to_string())?;
        serde_json::from_slice(&data).map_err(|e| e.to_string())
    }
}

/// The major.minor of a version string (`"6.4.0.9"` -> `(6, 4)`); `None`
/// unless both are numbers.
pub fn minor_version(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// The numeric components of a version, up to the first that is not one.
fn version_parts(version: &str) -> Vec<u64> {
    version
        .trim()
        .split('.')
        .map_while(|part| part.parse().ok())
        .collect()
}

/// One bundle set of a bundles directory.
#[derive(Debug, Clone)]
pub struct CatalogEntry {
    /// The subdirectory's name.
    pub dir_name: String,
    pub bundle_path: PathBuf,
    pub manifest: BundleManifest,
    version: Vec<u64>,
    minor: (u64, u64),
}

impl CatalogEntry {
    fn matches_region(&self, region: ServerRegion) -> bool {
        self.manifest
            .source_region
            .eq_ignore_ascii_case(region.as_str())
    }
}

/// The bundle sets in `dir`: every subdirectory with a `manifest.json` whose
/// `gameVersion` has a numeric major.minor and a `nuverse_schema_bundle.json`,
/// by subdirectory name. Anything else is skipped with a warning.
pub fn scan_bundles(dir: &Path) -> Result<Vec<CatalogEntry>, AppError> {
    let read = std::fs::read_dir(dir).map_err(|e| {
        AppError::IoError(format!(
            "Failed to read Nuverse schema bundles directory {}: {}",
            dir.display(),
            e
        ))
    })?;
    let mut entries = Vec::new();
    for entry in read {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        let manifest_path = path.join(MANIFEST_FILE);
        let bundle_path = path.join(BUNDLE_FILE);
        if !manifest_path.is_file() && !bundle_path.is_file() {
            continue;
        }
        let manifest = match BundleManifest::read(&manifest_path) {
            Ok(manifest) => manifest,
            Err(e) => {
                warn!(
                    "Skipping Nuverse schema bundle set {}: unreadable {}: {}",
                    path.display(),
                    MANIFEST_FILE,
                    e
                );
                continue;
            }
        };
        let Some(minor) = minor_version(&manifest.game_version) else {
            warn!(
                "Skipping Nuverse schema bundle set {}: gameVersion {:?} has no major.minor",
                path.display(),
                manifest.game_version
            );
            continue;
        };
        if !bundle_path.is_file() {
            warn!(
                "Skipping Nuverse schema bundle set {}: no {}",
                path.display(),
                BUNDLE_FILE
            );
            continue;
        }
        entries.push(CatalogEntry {
            dir_name,
            bundle_path,
            version: version_parts(&manifest.game_version),
            minor,
            manifest,
        });
    }
    entries.sort_by(|a, b| a.dir_name.cmp(&b.dir_name));
    Ok(entries)
}

/// The bundle set for `region` at data version major.minor `version`:
///
/// 1. among the sets not newer than the data (major.minor), the newest
///    major.minor: the exact one when there is one, else the newest older one
///    (stale, [`RegionSchema`] warns about it)
/// 2. within that major.minor: one generated from `region`'s own client
///    (`sourceRegion`) first, then the highest full `gameVersion`, then the
///    last subdirectory name, so the choice never depends on listing order
/// 3. with an unknown version, the newest set; when every set is newer than
///    the data, the oldest major.minor (chosen as in 2)
pub fn select_bundle(
    entries: &[CatalogEntry],
    region: ServerRegion,
    version: Option<(u64, u64)>,
) -> Option<&CatalogEntry> {
    let rank = |entry: &&CatalogEntry| {
        (
            entry.minor,
            entry.matches_region(region),
            entry.version.clone(),
            entry.dir_name.clone(),
        )
    };
    let best = entries
        .iter()
        .filter(|entry| version.is_none_or(|version| entry.minor <= version))
        .max_by_key(rank);
    if best.is_some() {
        return best;
    }
    let oldest = entries.iter().map(|entry| entry.minor).min()?;
    entries
        .iter()
        .filter(|entry| entry.minor == oldest)
        .max_by_key(rank)
}

/// Loaded stores by canonical bundle path, with the file's SHA-256: regions
/// on one file share one store.
type StoreCache = HashMap<PathBuf, (Weak<NuverseSchemaStore>, String)>;
static STORES: LazyLock<Mutex<StoreCache>> = LazyLock::new(Mutex::default);

/// Load (or share) the bundle at `path`. Returns the store and the SHA-256
/// (hex) of the file. Unresolved refs are reported once per load.
fn load_bundle(path: &Path) -> Result<(Arc<NuverseSchemaStore>, String), AppError> {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some((store, digest)) = STORES
        .lock()
        .get(&key)
        .and_then(|(store, digest)| Some((store.upgrade()?, digest.clone())))
    {
        return Ok((store, digest));
    }
    let data = std::fs::read(path).map_err(|e| {
        AppError::IoError(format!(
            "Failed to read nuverse schema bundle {}: {}",
            path.display(),
            e
        ))
    })?;
    let digest = hex::encode(sha2::Sha256::digest(&data));
    let store = Arc::new(NuverseSchemaStore::from_slice(&data)?);
    drop(data);
    if !store.unresolved_refs().is_empty() {
        warn!(
            "Nuverse schema bundle {} refers to {} type(s) it does not define; values of these \
             types pass through unrestored: {}",
            path.display(),
            store.unresolved_refs().len(),
            store.unresolved_refs().join(", ")
        );
    }
    let mut stores = STORES.lock();
    // Another region may have loaded the same file meanwhile: share its.
    if let Some((existing, digest)) = stores
        .get(&key)
        .and_then(|(store, digest)| Some((store.upgrade()?, digest.clone())))
    {
        return Ok((existing, digest));
    }
    stores.insert(key, (Arc::downgrade(&store), digest.clone()));
    Ok((store, digest))
}

/// The bundle a region restores with now.
#[derive(Clone)]
struct Selected {
    store: Arc<NuverseSchemaStore>,
    /// The bundle file (empty for a store handed in by a caller).
    path: PathBuf,
    /// The bundle's `gameVersion`, when a manifest states it.
    game_version: Option<String>,
    /// Its major.minor.
    game_minor: Option<(u64, u64)>,
    /// Directory mode: the data major.minor this bundle was chosen for.
    selected_for: Option<(u64, u64)>,
}

/// A major.minor.
type Minor = (u64, u64);

/// What a staleness verdict was made from: the bundle's major.minor (when
/// known) and the data's.
type Verdict = (Option<Minor>, Minor);

/// Directory mode: a bundle loaded for another data version than the
/// region's selection is for (the one replaced at a switch, or one loaded
/// for a response or a master of another version).
struct Alternate {
    selected: Selected,
    /// When it is not the best choice for its version: when to scan again.
    retry_at: Option<Instant>,
}

impl Alternate {
    /// Whether it restores data of major.minor `key` now.
    fn serves(&self, key: Minor) -> bool {
        self.selected.selected_for == Some(key)
            && self.retry_at.is_none_or(|at| Instant::now() < at)
    }
}

/// The region's data version as it is sent now (read when a decision is
/// made, so it is never older than the decision).
pub type LiveVersion<'a> = &'a (dyn Fn() -> Option<String> + Sync);

/// A Nuverse region's schema bundle: a fixed one, or one chosen from a bundles
/// directory by the region's version. See the module documentation.
pub struct RegionSchema {
    region: ServerRegion,
    /// Directory mode: where the bundle sets are.
    dir: Option<PathBuf>,
    selected: RwLock<Selected>,
    /// Directory mode: see [`Alternate`].
    alternate: Mutex<Option<Alternate>>,
    /// One reselection (or load of an alternate) at a time; callers that
    /// need one wait for it (see [`Self::store_for_response`]).
    reselect: tokio::sync::Mutex<()>,
    /// A choice that is not the best one yet (no set could be loaded, or the
    /// best-ranked set failed and a lower one was taken): for which
    /// major.minor (`None`: the data version was unknown), and when to scan
    /// again.
    retry: Mutex<Option<(Option<Minor>, Instant)>>,
    /// The inputs of the last staleness verdict.
    observed: Mutex<Option<Verdict>>,
}

impl RegionSchema {
    /// A fixed, already loaded bundle of unknown version (tests, library
    /// callers that load their own).
    pub fn fixed(region: ServerRegion, store: Arc<NuverseSchemaStore>) -> Arc<Self> {
        Arc::new(Self::new(
            region,
            None,
            Selected {
                store,
                path: PathBuf::new(),
                game_version: None,
                game_minor: None,
                selected_for: None,
            },
        ))
    }

    /// The schema of `region` as configured, `None` when the region's family
    /// restores nothing or no bundle is configured (an empty
    /// `nuverse_schema_bundle_path` and no `nuverse_schema_bundles_dir`).
    /// Directory mode chooses by the version file's dataVersion (the newest
    /// set while it is unknown: a region's app version is numbered its own
    /// way, TW's 4.2.x against CN-numbered sets). Fails when the configured
    /// bundle cannot be loaded, or no set of a bundles directory can.
    pub fn open(
        region: ServerRegion,
        config: &ServerConfig,
    ) -> Result<Option<Arc<Self>>, AppError> {
        if !protocol::for_region(region).uses_schema_bundle() {
            return Ok(None);
        }
        let path = &config.nuverse_schema_bundle_path;
        let dir = if !config.nuverse_schema_bundles_dir.is_empty() {
            PathBuf::from(&config.nuverse_schema_bundles_dir)
        } else if path.is_empty() {
            return Ok(None);
        } else if Path::new(path).is_dir() {
            PathBuf::from(path)
        } else {
            return Self::open_file(region, Path::new(path)).map(Some);
        };
        let version = startup_version(&config.version_path);
        Self::open_dir(region, dir, version.as_deref()).map(Some)
    }

    /// A fixed bundle file. Its version: the `gameVersion` of a
    /// `manifest.json` next to it that describes it, else of a set in its
    /// own directory or in the committed `Data/structures` whose manifest
    /// names its sha256 ([`identify_bundle`]).
    pub fn open_file(region: ServerRegion, path: &Path) -> Result<Arc<Self>, AppError> {
        Self::open_file_with(region, path, &[Path::new(COMMITTED_BUNDLES_DIR)])
    }

    /// [`Self::open_file`] with `known` as the directories of known sets.
    fn open_file_with(
        region: ServerRegion,
        path: &Path,
        known: &[&Path],
    ) -> Result<Arc<Self>, AppError> {
        let (store, digest) = load_bundle(path)?;
        let identified = identify_bundle(path, &digest, known);
        let label = region.as_str().to_uppercase();
        match &identified {
            Some((version, manifest)) => info!(
                "{} Nuverse schema bundle {} (gameVersion {}, from {})",
                label,
                path.display(),
                version,
                manifest.display()
            ),
            None => info!(
                "{} Nuverse schema bundle {} (no {} describes it: its gameVersion is unknown and \
                 staleness is not detected)",
                label,
                path.display(),
                MANIFEST_FILE
            ),
        }
        let game_version = identified.map(|(version, _)| version);
        let schema = Self::new(
            region,
            None,
            Selected {
                store,
                path: path.to_path_buf(),
                game_minor: game_version.as_deref().and_then(minor_version),
                game_version,
                selected_for: None,
            },
        );
        schema.publish_bundle_metric(None);
        Ok(Arc::new(schema))
    }

    /// Directory mode: the set for data version `version` in `dir` (unknown:
    /// the newest).
    pub fn open_dir(
        region: ServerRegion,
        dir: PathBuf,
        version: Option<&str>,
    ) -> Result<Arc<Self>, AppError> {
        let key = version.and_then(minor_version);
        let (selected, complete) = choose(&dir, region, key).counted(region)?;
        log_selected(region, &dir, &selected, version, None);
        let schema = Self::new(region, Some(dir), selected);
        if !complete {
            // Unknown version too: a set repaired later is picked up even
            // while the region sends no data version.
            *schema.retry.lock() = Some((key, Instant::now() + RESELECT_RETRY));
        }
        schema.publish_bundle_metric(None);
        schema.observe(&|| version.map(str::to_string));
        Ok(Arc::new(schema))
    }

    fn new(region: ServerRegion, dir: Option<PathBuf>, selected: Selected) -> Self {
        Self {
            region,
            dir,
            selected: RwLock::new(selected),
            alternate: Mutex::new(None),
            reselect: tokio::sync::Mutex::new(()),
            retry: Mutex::new(None),
            observed: Mutex::new(None),
        }
    }

    pub fn region(&self) -> ServerRegion {
        self.region
    }

    /// The bundle loaded now (no reselection, no staleness check).
    pub fn store(&self) -> Arc<NuverseSchemaStore> {
        self.selected.read().store.clone()
    }

    /// The loaded bundle's `gameVersion`, when a manifest states it.
    pub fn game_version(&self) -> Option<String> {
        self.selected.read().game_version.clone()
    }

    /// The loaded bundle's file (empty for [`Self::fixed`]).
    pub fn bundle_path(&self) -> PathBuf {
        self.selected.read().path.clone()
    }

    /// Whether the bundles are chosen from a directory by version.
    pub fn is_versioned(&self) -> bool {
        self.dir.is_some()
    }

    /// [`Self::store_for_response`] for data of the version the region sends
    /// now (`version` is both the request's and the region's).
    pub async fn store_for(&self, version: Option<&str>) -> Arc<NuverseSchemaStore> {
        let live = || version.map(str::to_string);
        self.store_for_response(version, &live).await
    }

    /// The bundle to restore an API response with: `sent` is the data
    /// version the request went out with (the data the body is in), `live`
    /// reads the version the region sends now. The live version drives the
    /// region's selection and the staleness verdict.
    ///
    /// In directory mode a live version of another major.minor than the
    /// current choice was made for reselects first; callers meanwhile wait
    /// for it (one scan, never a bundle of the other version). A response
    /// sent with another version than the selection is for (a login moved
    /// the region while it was in flight) restores with the set for its own
    /// version: the bundle the switch replaced, else one loaded for it
    /// without moving the selection (none loads: the selection's). `None` or
    /// an unparsable version: the loaded bundle.
    pub async fn store_for_response(
        &self,
        sent: Option<&str>,
        live: LiveVersion<'_>,
    ) -> Arc<NuverseSchemaStore> {
        if let Some(dir) = &self.dir {
            self.follow(dir, live).await;
        }
        let (store, selected_for) = {
            let selected = self.selected.read();
            (selected.store.clone(), selected.selected_for)
        };
        self.observe(live);
        let (Some(dir), Some(key)) = (&self.dir, sent.and_then(minor_version)) else {
            return store;
        };
        // The selection's version, or one whose choice failed and waits for
        // its retry (the selection was kept for it).
        if selected_for == Some(key) || self.retry_pending(Some(key)) {
            return store;
        }
        self.store_for_other(dir, key, sent.unwrap_or_default(), store)
            .await
    }

    /// The bundle to decode a master of data version `version` with (the
    /// version being produced, which the region does not send yet). Directory
    /// mode loads the set for it without changing the region's selection or
    /// its staleness verdict (those follow the version the region sends, so
    /// API responses keep the bundle of the data they are in); a set that
    /// cannot be loaded leaves the region's loaded bundle. A selection or
    /// an alternate that is a second-best choice is reused only until its
    /// retry is due. Fixed, `None` or unparsable: the loaded bundle.
    pub async fn store_for_master(&self, version: Option<&str>) -> Arc<NuverseSchemaStore> {
        let key = version.and_then(minor_version);
        let (Some(dir), Some(key)) = (&self.dir, key) else {
            return self.store();
        };
        let retry_due = self.retry_due(Some(key));
        let (store, selected_for) = {
            let selected = self.selected.read();
            (selected.store.clone(), selected.selected_for)
        };
        if selected_for == Some(key) && !retry_due {
            return store;
        }
        self.store_for_other(dir, key, version.unwrap_or_default(), store)
            .await
    }

    /// The set for data major.minor `key` (`version` for the logs) other
    /// than the selection: the alternate when it serves `key`, else one
    /// loaded for it, kept as the alternate. `fallback` when none loads.
    async fn store_for_other(
        &self,
        dir: &Path,
        key: Minor,
        version: &str,
        fallback: Arc<NuverseSchemaStore>,
    ) -> Arc<NuverseSchemaStore> {
        if let Some(store) = self.alternate_for(key) {
            return store;
        }
        let _guard = self.reselect.lock().await;
        // Another caller may have loaded it meanwhile.
        if let Some(store) = self.alternate_for(key) {
            return store;
        }
        let region = self.region;
        let label = region.as_str().to_uppercase();
        match choose_blocking(dir, region, Some(key)).await {
            Ok((chosen, complete)) => {
                info!(
                    "{} Data {} decodes with Nuverse schema bundle {} (gameVersion {})",
                    label,
                    version,
                    chosen.path.display(),
                    chosen.game_version.as_deref().unwrap_or("?")
                );
                let store = chosen.store.clone();
                *self.alternate.lock() = Some(Alternate {
                    selected: chosen,
                    retry_at: (!complete).then(|| Instant::now() + RESELECT_RETRY),
                });
                store
            }
            Err(e) => {
                error!(
                    "{} Could not choose a Nuverse schema bundle for data {} from {}; \
                     decoding with {}: {}",
                    label,
                    version,
                    dir.display(),
                    self.bundle_path().display(),
                    e
                );
                fallback
            }
        }
    }

    /// The alternate's store when it serves data major.minor `key`.
    fn alternate_for(&self, key: Minor) -> Option<Arc<NuverseSchemaStore>> {
        self.alternate
            .lock()
            .as_ref()
            .filter(|alternate| alternate.serves(key))
            .map(|alternate| alternate.selected.store.clone())
    }

    /// Move the selection to the live version when it calls for a scan,
    /// waiting for a reselection in flight.
    async fn follow(&self, dir: &Path, live: LiveVersion<'_>) {
        if !self.needs_reselect(live().as_deref().and_then(minor_version)) {
            return;
        }
        let guard = self.reselect.lock().await;
        // Read again: the version may have moved, or another caller finished
        // this scan, while this one waited.
        let version = live();
        let key = version.as_deref().and_then(minor_version);
        if self.needs_reselect(key) {
            self.reselect(guard, dir, key, version.as_deref()).await;
        }
    }

    /// Whether the retry of a second-best choice for `key` is due.
    fn retry_due(&self, key: Option<Minor>) -> bool {
        let retry = *self.retry.lock();
        retry.is_some_and(|(pending, at)| pending == key && Instant::now() >= at)
    }

    /// Whether a second-best (or failed) choice for `key` waits for a retry.
    fn retry_pending(&self, key: Option<Minor>) -> bool {
        let retry = *self.retry.lock();
        retry.is_some_and(|(pending, _)| pending == key)
    }

    /// Whether data of major.minor `key` calls for a scan: another
    /// major.minor than the choice was made for, unless a failed choice for
    /// it waits; the same one (or, with `None`, an unknown version) when its
    /// choice was not the best and the wait is over.
    fn needs_reselect(&self, key: Option<Minor>) -> bool {
        let retry = *self.retry.lock();
        if let Some((pending, at)) = retry {
            if pending == key {
                return Instant::now() >= at;
            }
        }
        key.is_some() && self.selected.read().selected_for != key
    }

    async fn reselect(
        &self,
        _guard: tokio::sync::MutexGuard<'_, ()>,
        dir: &Path,
        key: Option<Minor>,
        version: Option<&str>,
    ) {
        let region = self.region;
        let label = region.as_str().to_uppercase();
        let shown = version.filter(|v| !v.is_empty()).unwrap_or("unknown");
        let result = choose_blocking(dir, region, key).await;
        match result {
            Ok((next, complete)) => {
                let next_retry = (!complete).then(|| Instant::now() + RESELECT_RETRY);
                let previous_retry =
                    std::mem::replace(&mut *self.retry.lock(), next_retry.map(|at| (key, at)));
                let previous = self.selected.read().clone();
                if next.path == previous.path {
                    self.selected.write().selected_for = key;
                    crate::telemetry::nuverse_schema_reload(region, "kept");
                    info!(
                        "{} Version {} still restores with Nuverse schema bundle {}",
                        label,
                        shown,
                        previous.path.display()
                    );
                    return;
                }
                log_selected(region, dir, &next, version, Some(&previous));
                *self.selected.write() = next;
                // Responses still in flight with the replaced version restore
                // with it.
                let retry_at = previous_retry
                    .filter(|(pending, _)| *pending == previous.selected_for)
                    .map(|(_, at)| at);
                let replaced = previous.clone();
                *self.alternate.lock() = Some(Alternate {
                    selected: previous,
                    retry_at,
                });
                crate::telemetry::nuverse_schema_reload(region, "switched");
                self.publish_bundle_metric(Some(&replaced));
            }
            Err(e) => {
                *self.retry.lock() = Some((key, Instant::now() + RESELECT_RETRY));
                error!(
                    "{} Could not choose a Nuverse schema bundle for version {} from {}; keeping \
                     {} (retried in {} s): {}",
                    label,
                    shown,
                    dir.display(),
                    self.bundle_path().display(),
                    RESELECT_RETRY.as_secs(),
                    e
                );
            }
        }
    }

    /// Judge the loaded bundle against the live data version (unknown:
    /// nothing to judge). Both are read under the verdict's lock, so a
    /// verdict is never made from a selection or a version another caller
    /// has already replaced. Logs and sets the gauge only when the verdict's
    /// inputs change.
    fn observe(&self, live: LiveVersion<'_>) {
        let mut observed = self.observed.lock();
        let Some(key) = live().as_deref().and_then(minor_version) else {
            return;
        };
        let (bundle_minor, game_version) = {
            let selected = self.selected.read();
            (selected.game_minor, selected.game_version.clone())
        };
        let previous = observed.replace((bundle_minor, key));
        if previous == Some((bundle_minor, key)) {
            return;
        }
        let was_stale = previous.is_some_and(|(bundle, data)| bundle.is_some_and(|b| b < data));
        let stale = bundle_minor.is_some_and(|bundle| bundle < key);
        crate::telemetry::nuverse_schema_stale(self.region, stale);
        let label = self.region.as_str().to_uppercase();
        if stale {
            warn!(
                "{} Nuverse schema bundle (gameVersion {}) is older than the region's data ({}.{}): \
                 records whose keys moved are mislabelled and new fields are dropped. Add a \
                 bundle set for {}.{} (docs/nuverse-schema-guide.md)",
                label,
                game_version.as_deref().unwrap_or("?"),
                key.0,
                key.1,
                key.0,
                key.1
            );
        } else if was_stale {
            info!(
                "{} Nuverse schema bundle (gameVersion {}) is no longer behind the region's data ({}.{})",
                label,
                game_version.as_deref().unwrap_or("?"),
                key.0,
                key.1
            );
        }
    }

    /// Publish the loaded bundle's version, and drop `replaced` (the bundle
    /// this schema restored with before a switch) to 0.
    fn publish_bundle_metric(&self, replaced: Option<&Selected>) {
        let label = |version: Option<&str>| version.unwrap_or("unknown").to_string();
        let game_version = label(self.game_version().as_deref());
        let replaced = replaced.map(|selected| label(selected.game_version.as_deref()));
        crate::telemetry::nuverse_schema_bundle(self.region, &game_version, replaced.as_deref());
    }
}

/// The outcome of [`choose`].
struct Choice {
    /// The loaded set, or why none could be.
    result: Result<Selected, AppError>,
    /// How many better-ranked sets could not be loaded (each logged).
    failed: usize,
}

impl Choice {
    /// Whether the best-ranked set was loaded.
    fn complete(&self) -> bool {
        self.result.is_ok() && self.failed == 0
    }

    /// Count the failures (`failed`: one per set that could not be loaded,
    /// one when there was none to load) on the caller's thread, where the
    /// metrics recorder is, and hand back the result.
    fn counted(self, region: ServerRegion) -> Result<(Selected, bool), AppError> {
        let complete = self.complete();
        let failures = match (&self.result, self.failed) {
            (Err(_), 0) => 1,
            (_, failed) => failed,
        };
        for _ in 0..failures {
            crate::telemetry::nuverse_schema_reload(region, "failed");
        }
        self.result.map(|selected| (selected, complete))
    }
}

/// Scan `dir`, choose the set for `key` and load it (blocking). Sets are
/// tried in [`select_bundle`] order: one that cannot be loaded is logged and
/// passed over for the next.
fn choose(dir: &Path, region: ServerRegion, key: Option<Minor>) -> Choice {
    let label = region.as_str().to_uppercase();
    let mut entries = match scan_bundles(dir) {
        Ok(entries) => entries,
        Err(e) => {
            return Choice {
                result: Err(e),
                failed: 0,
            }
        }
    };
    let mut failed = 0;
    loop {
        let Some(index) = select_bundle(&entries, region, key)
            .and_then(|best| entries.iter().position(|entry| std::ptr::eq(entry, best)))
        else {
            return Choice {
                result: Err(AppError::IoError(format!(
                    "No Nuverse schema bundle set (<name>/{} + {}) in {}{}",
                    MANIFEST_FILE,
                    BUNDLE_FILE,
                    dir.display(),
                    if failed > 0 { " could be loaded" } else { "" }
                ))),
                failed,
            };
        };
        let entry = &entries[index];
        let (store, digest) = match load_bundle(&entry.bundle_path) {
            Ok(loaded) => loaded,
            Err(e) => {
                error!(
                    "{} Skipping Nuverse schema bundle set {}: {}",
                    label,
                    entry.bundle_path.display(),
                    e
                );
                failed += 1;
                entries.remove(index);
                continue;
            }
        };
        if let Some(expected) = entry.manifest.sha256.get(BUNDLE_FILE) {
            if !expected.eq_ignore_ascii_case(&digest) {
                warn!(
                    "{} Nuverse schema bundle {} does not match the sha256 in its {} (used anyway; \
                     regenerate the manifest)",
                    label,
                    entry.bundle_path.display(),
                    MANIFEST_FILE
                );
            }
        }
        return Choice {
            result: Ok(Selected {
                store,
                path: entry.bundle_path.clone(),
                game_version: Some(entry.manifest.game_version.clone()),
                game_minor: Some(entry.minor),
                selected_for: key,
            }),
            failed,
        };
    }
}

/// [`choose`] on a blocking thread, its failures counted here.
async fn choose_blocking(
    dir: &Path,
    region: ServerRegion,
    key: Option<Minor>,
) -> Result<(Selected, bool), AppError> {
    let job_dir = dir.to_path_buf();
    match tokio::task::spawn_blocking(move || choose(&job_dir, region, key)).await {
        Ok(choice) => choice.counted(region),
        Err(e) => {
            crate::telemetry::nuverse_schema_reload(region, "failed");
            Err(AppError::Internal(format!(
                "schema bundle selection: {}",
                e
            )))
        }
    }
}

fn log_selected(
    region: ServerRegion,
    dir: &Path,
    selected: &Selected,
    version: Option<&str>,
    previous: Option<&Selected>,
) {
    let label = region.as_str().to_uppercase();
    let game_version = selected.game_version.as_deref().unwrap_or("?");
    let version = version.filter(|v| !v.is_empty()).unwrap_or("unknown");
    match previous {
        Some(previous) => info!(
            "{} Version {} restores with Nuverse schema bundle {} (gameVersion {}) from {}, \
             replacing {} (gameVersion {})",
            label,
            version,
            selected.path.display(),
            game_version,
            dir.display(),
            previous.path.display(),
            previous.game_version.as_deref().unwrap_or("?")
        ),
        None => info!(
            "{} Version {} restores with Nuverse schema bundle {} (gameVersion {}) from {}",
            label,
            version,
            selected.path.display(),
            game_version,
            dir.display()
        ),
    }
    if let (Some(bundle), Some(data)) = (selected.game_minor, selected.selected_for) {
        if bundle > data {
            warn!(
                "{} Every Nuverse schema bundle in {} is newer than version {}; using the oldest \
                 (gameVersion {})",
                label,
                dir.display(),
                version,
                game_version
            );
        }
    }
}

/// Where the image ships the committed bundle sets (relative to the working
/// directory, as the default `nuverse_schema_bundle_path` is).
const COMMITTED_BUNDLES_DIR: &str = "Data/structures";

/// The `gameVersion` of the bundle file at `path` (SHA-256 `digest`) and the
/// manifest that states it: a `manifest.json` next to it whose sha256 of
/// `nuverse_schema_bundle.json` is `digest`, else the first (by path) set in
/// the file's own directory or in one of `known` whose manifest names that
/// digest. So the legacy root copy is the 6.0.0 set and a renamed copy such
/// as `/runtime/schema.json` is the set it was copied from.
fn identify_bundle(path: &Path, digest: &str, known: &[&Path]) -> Option<(String, PathBuf)> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let sibling = parent.join(MANIFEST_FILE);
    if let Some(version) = described_version(&sibling, digest) {
        return Some((version, sibling));
    }
    let mut matches: Vec<(PathBuf, String)> = Vec::new();
    let mut seen = Vec::new();
    for dir in std::iter::once(parent).chain(known.iter().copied()) {
        let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if seen.contains(&canonical) {
            continue;
        }
        seen.push(canonical);
        let Ok(read) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in read.flatten() {
            let manifest = entry.path().join(MANIFEST_FILE);
            if let Some(version) = described_version(&manifest, digest) {
                matches.push((manifest, version));
            }
        }
    }
    matches.sort();
    matches
        .into_iter()
        .next()
        .map(|(manifest, version)| (version, manifest))
}

/// The `gameVersion` (with a numeric major.minor) of the manifest at
/// `manifest_path` when its sha256 of `nuverse_schema_bundle.json` is `digest`.
fn described_version(manifest_path: &Path, digest: &str) -> Option<String> {
    let manifest = BundleManifest::read(manifest_path).ok()?;
    let described = manifest
        .sha256
        .get(BUNDLE_FILE)
        .is_some_and(|expected| expected.eq_ignore_ascii_case(digest));
    (described && minor_version(&manifest.game_version).is_some()).then_some(manifest.game_version)
}

/// The version a directory-mode region chooses its first bundle by: the
/// version file's dataVersion (missing, empty or unreadable: unknown, so the
/// newest set). Not the appVersion: regions number their app versions their
/// own way (TW 4.2.x) while the data versions and the sets follow CN's.
fn startup_version(version_path: &str) -> Option<String> {
    if version_path.is_empty() {
        return None;
    }
    let data = std::fs::read(version_path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&data).ok()?;
    value
        .get("dataVersion")
        .and_then(serde_json::Value::as_str)
        .filter(|version| minor_version(version).is_some())
        .map(str::to_string)
}

#[cfg(test)]
#[path = "schema_bundles_tests.rs"]
mod tests;
