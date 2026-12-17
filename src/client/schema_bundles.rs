//! Which Nuverse schema bundle a region restores with, and whether it is
//! behind the region's data (docs/nuverse-schema-guide.md).
//!
//! - `servers.<region>.nuverse_schema_bundle_path` naming a file: that bundle,
//!   for the life of the process, exactly as before. When a `manifest.json`
//!   next to it describes it (its `sha256` of `nuverse_schema_bundle.json`
//!   matches the file), the manifest's `gameVersion` is the bundle's version;
//!   otherwise the version is unknown and staleness is not judged
//! - The path naming a directory, or `nuverse_schema_bundles_dir` set (which
//!   wins): a bundle *set* is chosen from the directory's subdirectories
//!   (`<dir>/<any name>/manifest.json` + `nuverse_schema_bundle.json`, the
//!   layout of `Data/structures/<game-version>/`) by the major.minor of the
//!   region's data version (its app version while the data version is
//!   unknown), see [`select_bundle`]. When the version moves to another
//!   major.minor the directory is scanned again and the choice redone
//!   ([`RegionSchema::store_for`]); a failed reselection keeps the loaded
//!   bundle and is retried a minute later
//! - Stale: the bundle's `gameVersion` major.minor is below the data's. It
//!   is a warning (once per change) and `haruki_sekai_nuverse_schema_stale`,
//!   never an error: a stale bundle mislabels what moved, an absent one
//!   restores nothing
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

/// A Nuverse region's schema bundle: a fixed one, or one chosen from a bundles
/// directory by the region's version. See the module documentation.
pub struct RegionSchema {
    region: ServerRegion,
    /// Directory mode: where the bundle sets are.
    dir: Option<PathBuf>,
    selected: RwLock<Selected>,
    /// One reselection at a time.
    reselect: tokio::sync::Mutex<()>,
    /// A failed reselection: for which major.minor, and when to try again.
    retry: Mutex<Option<(Minor, Instant)>>,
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
    /// Directory mode chooses by the version file's data version (its
    /// appVersion when that is empty; the newest set when neither is known).
    /// Fails when the configured bundle cannot be loaded, or a bundles
    /// directory has no usable set.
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

    /// A fixed bundle file; its version from a `manifest.json` next to it
    /// that describes it.
    pub fn open_file(region: ServerRegion, path: &Path) -> Result<Arc<Self>, AppError> {
        let (store, digest) = load_bundle(path)?;
        let game_version = sibling_manifest_version(path, &digest);
        let label = region.as_str().to_uppercase();
        match &game_version {
            Some(version) => info!(
                "{} Nuverse schema bundle {} (gameVersion {})",
                label,
                path.display(),
                version
            ),
            None => info!(
                "{} Nuverse schema bundle {} (no {} next to it describes it: its gameVersion is \
                 unknown and staleness is not detected)",
                label,
                path.display(),
                MANIFEST_FILE
            ),
        }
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
        schema.publish_bundle_metric();
        Ok(Arc::new(schema))
    }

    /// Directory mode: the set for `version` (data or app version) in `dir`.
    pub fn open_dir(
        region: ServerRegion,
        dir: PathBuf,
        version: Option<&str>,
    ) -> Result<Arc<Self>, AppError> {
        let key = version.and_then(minor_version);
        let selected = choose(&dir, region, key)?;
        log_selected(region, &dir, &selected, version, None);
        let schema = Self::new(region, Some(dir), selected);
        schema.publish_bundle_metric();
        schema.observe(key);
        Ok(Arc::new(schema))
    }

    fn new(region: ServerRegion, dir: Option<PathBuf>, selected: Selected) -> Self {
        Self {
            region,
            dir,
            selected: RwLock::new(selected),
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

    /// The bundle to restore data of `version` (a data version, or an app
    /// version while the data version is unknown) with. In directory mode a
    /// version of another major.minor than the current choice was made for
    /// reselects first; every mode judges staleness against it. `None` or an
    /// unparsable version: the loaded bundle, nothing judged.
    pub async fn store_for(&self, version: Option<&str>) -> Arc<NuverseSchemaStore> {
        let key = version.and_then(minor_version);
        if let (Some(dir), Some(key)) = (&self.dir, key) {
            if self.selected.read().selected_for != Some(key) {
                self.reselect(dir, key, version.unwrap_or_default()).await;
            }
        }
        self.observe(key);
        self.store()
    }

    async fn reselect(&self, dir: &Path, key: (u64, u64), version: &str) {
        let _guard = self.reselect.lock().await;
        if self.selected.read().selected_for == Some(key) {
            return;
        }
        if let Some((failed, at)) = *self.retry.lock() {
            if failed == key && Instant::now() < at {
                return;
            }
        }
        let region = self.region;
        let job_dir = dir.to_path_buf();
        let result = tokio::task::spawn_blocking(move || choose(&job_dir, region, Some(key)))
            .await
            .map_err(|e| AppError::Internal(format!("schema bundle reselection: {}", e)))
            .and_then(|result| result);
        match result {
            Ok(next) => {
                *self.retry.lock() = None;
                let previous = self.selected.read().clone();
                if next.path == previous.path {
                    self.selected.write().selected_for = Some(key);
                    crate::telemetry::nuverse_schema_reload(region, "kept");
                    info!(
                        "{} Version {} still restores with Nuverse schema bundle {}",
                        region.as_str().to_uppercase(),
                        version,
                        previous.path.display()
                    );
                    return;
                }
                log_selected(region, dir, &next, Some(version), Some(&previous));
                *self.selected.write() = next;
                crate::telemetry::nuverse_schema_reload(region, "switched");
                self.publish_bundle_metric();
            }
            Err(e) => {
                *self.retry.lock() = Some((key, Instant::now() + RESELECT_RETRY));
                crate::telemetry::nuverse_schema_reload(region, "failed");
                error!(
                    "{} Could not choose a Nuverse schema bundle for version {} from {}; keeping \
                     {} (retried in {} s): {}",
                    region.as_str().to_uppercase(),
                    version,
                    dir.display(),
                    self.bundle_path().display(),
                    RESELECT_RETRY.as_secs(),
                    e
                );
            }
        }
    }

    /// Judge staleness against data major.minor `key` (unknown: nothing to
    /// judge). Logs and sets the gauge only when the verdict's inputs change.
    fn observe(&self, key: Option<(u64, u64)>) {
        let Some(key) = key else {
            return;
        };
        let (bundle_minor, game_version) = {
            let selected = self.selected.read();
            (selected.game_minor, selected.game_version.clone())
        };
        let mut observed = self.observed.lock();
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

    fn publish_bundle_metric(&self) {
        let game_version = self.game_version();
        crate::telemetry::nuverse_schema_bundle(
            self.region,
            game_version.as_deref().unwrap_or("unknown"),
        );
    }
}

/// Scan `dir`, choose the set for `key` and load it (blocking).
fn choose(dir: &Path, region: ServerRegion, key: Option<(u64, u64)>) -> Result<Selected, AppError> {
    let entries = scan_bundles(dir)?;
    let entry = select_bundle(&entries, region, key).ok_or_else(|| {
        AppError::IoError(format!(
            "No Nuverse schema bundle set (<name>/{} + {}) in {}",
            MANIFEST_FILE,
            BUNDLE_FILE,
            dir.display()
        ))
    })?;
    let (store, digest) = load_bundle(&entry.bundle_path)?;
    if let Some(expected) = entry.manifest.sha256.get(BUNDLE_FILE) {
        if !expected.eq_ignore_ascii_case(&digest) {
            warn!(
                "{} Nuverse schema bundle {} does not match the sha256 in its {} (used anyway; \
                 regenerate the manifest)",
                region.as_str().to_uppercase(),
                entry.bundle_path.display(),
                MANIFEST_FILE
            );
        }
    }
    Ok(Selected {
        store,
        path: entry.bundle_path.clone(),
        game_version: Some(entry.manifest.game_version.clone()),
        game_minor: Some(entry.minor),
        selected_for: key,
    })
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

/// The `gameVersion` of the `manifest.json` next to `path` when its sha256 of
/// `nuverse_schema_bundle.json` is `digest` (it describes this file).
fn sibling_manifest_version(path: &Path, digest: &str) -> Option<String> {
    let manifest_path = path.parent()?.join(MANIFEST_FILE);
    let manifest = BundleManifest::read(&manifest_path).ok()?;
    let described = manifest
        .sha256
        .get(BUNDLE_FILE)
        .is_some_and(|expected| expected.eq_ignore_ascii_case(digest));
    (described && !manifest.game_version.is_empty()).then_some(manifest.game_version)
}

/// The version a directory-mode region chooses its first bundle by: the
/// version file's dataVersion, else its appVersion (missing or unreadable:
/// unknown).
fn startup_version(version_path: &str) -> Option<String> {
    if version_path.is_empty() {
        return None;
    }
    let data = std::fs::read(version_path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&data).ok()?;
    ["dataVersion", "appVersion"]
        .into_iter()
        .filter_map(|field| value.get(field).and_then(serde_json::Value::as_str))
        .find(|version| minor_version(version).is_some())
        .map(str::to_string)
}

#[cfg(test)]
#[path = "schema_bundles_tests.rs"]
mod tests;
