//! Where an ingest run reads master data from: the manifest of a region
//! ([`ManifestSource`]) and the content of its files ([`BlobSource`]).
//!
//! - [`RegistryClient`]: the registry's `current` and `blob/{sha256}` (the
//!   default, `ingest.source: registry`; production)
//! - [`LocalSource`]: the master directories of this node
//!   (`ingest.source: local`, `servers.<region>.master_dir` and
//!   `version_path`): a single node without a registry, the replacement of
//!   the deprecated in-sync ingest and `run_ingest` (docs/deprecations.md)
//!
//! A run never chooses the data: it reads the source's manifest, writes the
//! files that changed, and restarts from a new manifest when a file it
//! listed is gone ([`Gone`]). A local directory that is not one complete
//! version right now is [`NotSettled`]: the run waits for the next trigger.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::time::SystemTime;

use anyhow::{anyhow, bail, Result};

use super::registry_client::{BlobReader, Gone, RegistryClient};
use crate::config::{Config, IngestConfig, IngestSourceKind, ServerRegion};
use sekai_core::manifest::{
    build_master_manifest, file_sha256, MasterManifest, MasterManifestFile,
};

/// The manifest side of a source.
pub trait ManifestSource: Send + Sync {
    /// What logs and skip reasons call the source (`registry unavailable:
    /// ...`).
    fn kind(&self) -> &'static str;

    /// Whether a run can read the source now; `Err(reason)` skips the run
    /// with that reason (every target of the region).
    fn ready(&self) -> impl Future<Output = Result<(), String>> + Send;

    /// The region's manifest now; `None` when it has none yet.
    fn current(
        &self,
        region: ServerRegion,
    ) -> impl Future<Output = Result<Option<MasterManifest>>> + Send;
}

/// The content side of a source.
pub trait BlobSource: Send + Sync {
    /// Start reading one file of a manifest the source returned. The reader
    /// fails at its end unless the bytes match the entry's size and SHA-256;
    /// a file the source no longer has is a [`Gone`] error (the run restarts
    /// from the new manifest).
    fn open_blob(
        &self,
        region: ServerRegion,
        file: &MasterManifestFile,
    ) -> impl Future<Output = Result<BlobReader>> + Send;
}

impl ManifestSource for RegistryClient {
    fn kind(&self) -> &'static str {
        "registry"
    }

    /// The registry must serve from its database (`blob_store: pg`): an fs
    /// registry's `blob/` URLs die with every publish.
    async fn ready(&self) -> Result<(), String> {
        match self.blob_store().await {
            Ok(kind) if kind == "pg" => Ok(()),
            Ok(kind) => Err(format!(
                "registry blob store is {kind:?}; the ingester requires pg"
            )),
            Err(e) => Err(format!("registry unavailable: {e:#}")),
        }
    }

    async fn current(&self, region: ServerRegion) -> Result<Option<MasterManifest>> {
        RegistryClient::current(self, region).await
    }
}

impl BlobSource for RegistryClient {
    async fn open_blob(
        &self,
        region: ServerRegion,
        file: &MasterManifestFile,
    ) -> Result<BlobReader> {
        RegistryClient::open_blob(self, region, &file.sha256, file.size).await
    }
}

/// A local master directory that is not one complete version right now: a
/// `*.json` file is newer than the version file (the producer or syncer is
/// writing a new version, or its last update stopped part-way), or the
/// version file kept changing while the manifest was built. The run ingests
/// nothing and waits for the next trigger (`TargetOutcome::Waiting`).
#[derive(Debug)]
pub struct NotSettled(pub String);

impl std::fmt::Display for NotSettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "master directory is not settled: {}", self.0)
    }
}

impl std::error::Error for NotSettled {}

/// One region's master directory and version file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalDir {
    pub master_dir: String,
    /// The version file the manifest's versions come from. Empty leaves them
    /// empty and turns the settle check off ([`LocalSource`]);
    /// [`LocalSource::from_config`] requires one.
    pub version_path: String,
}

/// The master directories of this node (`ingest.source: local`). The
/// manifest is built the way the registry builds one (`build_master_manifest`:
/// every `*.json`, digests cached by mtime and size, versions from the
/// version file); a file is read from the directory and checked against it.
///
/// The producer and the syncer write a new version into the live directory
/// one file at a time (temp file and rename), prune, and only then write the
/// version file. A manifest is therefore taken only from a settled directory
/// (else [`NotSettled`]): no `*.json` newer than the version file, and the
/// version file unchanged while the manifest was built. A directory whose
/// update failed part-way stays unsettled until an update completes.
#[derive(Debug, Clone, Default)]
pub struct LocalSource {
    dirs: BTreeMap<ServerRegion, LocalDir>,
}

impl LocalSource {
    pub fn new(dirs: impl IntoIterator<Item = (ServerRegion, LocalDir)>) -> Self {
        Self {
            dirs: dirs.into_iter().collect(),
        }
    }

    /// The directories of `regions` from `servers.<region>`; a region without
    /// a `master_dir` or a `version_path` is an error.
    pub fn from_config(config: &Config, regions: &[ServerRegion]) -> Result<Self> {
        let mut dirs = BTreeMap::new();
        for region in regions {
            let Some(server) = config.servers.get(region) else {
                bail!(
                    "ingest.source is local, but servers.{}.master_dir is not set",
                    region.as_str()
                );
            };
            for (key, value) in [
                ("master_dir", &server.master_dir),
                ("version_path", &server.version_path),
            ] {
                if value.trim().is_empty() {
                    bail!(
                        "ingest.source is local, but servers.{}.{key} is not set",
                        region.as_str()
                    );
                }
            }
            dirs.insert(
                *region,
                LocalDir {
                    master_dir: server.master_dir.clone(),
                    version_path: server.version_path.clone(),
                },
            );
        }
        Ok(Self { dirs })
    }

    pub fn dirs(&self) -> &BTreeMap<ServerRegion, LocalDir> {
        &self.dirs
    }

    fn dir(&self, region: ServerRegion) -> Result<&LocalDir> {
        self.dirs
            .get(&region)
            .ok_or_else(|| anyhow!("no master directory for region {}", region.as_str()))
    }
}

impl ManifestSource for LocalSource {
    fn kind(&self) -> &'static str {
        "local master directory"
    }

    async fn ready(&self) -> Result<(), String> {
        Ok(())
    }

    /// `None` while the directory holds no `*.json` yet (the producer has not
    /// written its first dump); [`NotSettled`] while it is not one complete
    /// version.
    async fn current(&self, region: ServerRegion) -> Result<Option<MasterManifest>> {
        let dir = self.dir(region)?.clone();
        let manifest = tokio::task::spawn_blocking(move || settled_manifest(region, &dir))
            .await
            .map_err(|e| anyhow!("manifest task: {e}"))??;
        Ok((!manifest.files.is_empty()).then_some(manifest))
    }
}

/// Manifests built before giving up on a version file that keeps changing
/// (each change is a write of the version file during the build).
const MANIFEST_ATTEMPTS: usize = 3;

/// The directory's manifest, taken only while it is settled: the version
/// file did not change while the manifest was built, and no `*.json` is newer
/// than it. A new file renamed in before the manifest read it is still there
/// (with its mtime) when the directory is checked afterwards, so a manifest
/// that mixes two versions is never returned while the version file is the
/// one written before the update.
fn settled_manifest(region: ServerRegion, dir: &LocalDir) -> Result<MasterManifest> {
    let build = || {
        build_master_manifest(region, &dir.master_dir, &dir.version_path)
            .map_err(|e| anyhow!("{e}"))
    };
    if dir.version_path.is_empty() {
        return build();
    }
    for _ in 0..MANIFEST_ATTEMPTS {
        let before = version_stamp(&dir.version_path)?;
        let manifest = build()?;
        if version_stamp(&dir.version_path)? != before {
            continue;
        }
        if let Some(name) = newer_than(&dir.master_dir, before.0)? {
            return Err(NotSettled(format!(
                "{name} is newer than the version file (a new version is being written, or the last update did not finish)"
            ))
            .into());
        }
        return Ok(manifest);
    }
    Err(NotSettled("the version file kept changing while the manifest was built".into()).into())
}

/// The version file's (mtime, size).
fn version_stamp(path: &str) -> Result<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).map_err(|e| anyhow!("version file: {e}"))?;
    let modified = meta
        .modified()
        .map_err(|e| anyhow!("version file mtime: {e}"))?;
    Ok((modified, meta.len()))
}

/// The newest `*.json` of `master_dir` (the files a manifest lists) modified
/// after `since`, if any.
fn newer_than(master_dir: &str, since: SystemTime) -> Result<Option<String>> {
    let mut newest: Option<(SystemTime, String)> = None;
    for entry in std::fs::read_dir(master_dir).map_err(|e| anyhow!("{master_dir}: {e}"))? {
        let entry = entry.map_err(|e| anyhow!("{master_dir}: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") || name.starts_with('.') {
            continue;
        }
        let meta = match std::fs::metadata(entry.path()) {
            Ok(meta) => meta,
            // Pruned since it was listed.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(anyhow!("{name}: {e}")),
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().map_err(|e| anyhow!("{name} mtime: {e}"))?;
        if modified > since && newest.as_ref().is_none_or(|(t, _)| modified > *t) {
            newest = Some((modified, name));
        }
    }
    Ok(newest.map(|(_, name)| name))
}

impl BlobSource for LocalSource {
    async fn open_blob(
        &self,
        region: ServerRegion,
        file: &MasterManifestFile,
    ) -> Result<BlobReader> {
        if !sekai_core::fs::is_safe_path_component(&file.name) {
            bail!("unsafe master file name {:?}", file.name);
        }
        let path = Path::new(&self.dir(region)?.master_dir).join(&file.name);
        let file = file.clone();
        tokio::task::spawn_blocking(move || open_local(&path, &file))
            .await
            .map_err(|e| anyhow!("open task: {e}"))?
    }
}

/// Open a listed file and check it still is the listed content: gone or
/// changed since the manifest is [`Gone`]. The check reuses the digest the
/// manifest cached for the file's (mtime, size), so an unchanged file is not
/// hashed twice; the reader verifies the bytes it actually reads.
fn open_local(path: &Path, file: &MasterManifestFile) -> Result<BlobReader> {
    let handle = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Gone(format!("file {}", file.name)).into())
        }
        Err(e) => return Err(anyhow!("opening {}: {e}", file.name)),
    };
    let meta = handle
        .metadata()
        .map_err(|e| anyhow!("reading {}: {e}", file.name))?;
    let digest = file_sha256(path, &meta).map_err(|e| anyhow!("hashing {}: {e}", file.name))?;
    if meta.len() != file.size || digest != file.sha256 {
        return Err(Gone(format!("file {} (changed since the manifest)", file.name)).into());
    }
    Ok(BlobReader::from_file(handle, &file.sha256, file.size))
}

/// The source `ingest.source` selects.
pub enum IngestSource {
    Registry(RegistryClient),
    Local(LocalSource),
}

impl IngestSource {
    /// The source of an `ingest` section: the registry at `registry_url`, or
    /// the master directories of `config.servers` for every region a target
    /// ingests.
    pub fn from_config(config: &Config, ingest: &IngestConfig) -> Result<Self> {
        match ingest.source {
            IngestSourceKind::Registry => Ok(Self::registry(ingest)),
            IngestSourceKind::Local => {
                let mut regions: Vec<ServerRegion> = ingest
                    .targets
                    .iter()
                    .flat_map(|t| t.regions.iter().copied())
                    .collect();
                regions.sort();
                regions.dedup();
                Ok(Self::Local(LocalSource::from_config(config, &regions)?))
            }
        }
    }

    pub fn registry(ingest: &IngestConfig) -> Self {
        Self::Registry(RegistryClient::new(&ingest.registry_url))
    }

    /// The registry's base URL; `None` for a local source.
    pub fn registry_base(&self) -> Option<&str> {
        match self {
            Self::Registry(client) => Some(client.base()),
            Self::Local(_) => None,
        }
    }

    /// One line for the startup log.
    pub fn describe(&self) -> String {
        match self {
            Self::Registry(client) => format!("registry {}", client.base()),
            Self::Local(local) => format!(
                "local master directories ({})",
                local
                    .dirs()
                    .iter()
                    .map(|(region, dir)| format!("{}: {}", region.as_str(), dir.master_dir))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

impl ManifestSource for IngestSource {
    fn kind(&self) -> &'static str {
        match self {
            Self::Registry(s) => s.kind(),
            Self::Local(s) => s.kind(),
        }
    }

    async fn ready(&self) -> Result<(), String> {
        match self {
            Self::Registry(s) => s.ready().await,
            Self::Local(s) => s.ready().await,
        }
    }

    async fn current(&self, region: ServerRegion) -> Result<Option<MasterManifest>> {
        match self {
            Self::Registry(s) => ManifestSource::current(s, region).await,
            Self::Local(s) => s.current(region).await,
        }
    }
}

impl BlobSource for IngestSource {
    async fn open_blob(
        &self,
        region: ServerRegion,
        file: &MasterManifestFile,
    ) -> Result<BlobReader> {
        match self {
            Self::Registry(s) => BlobSource::open_blob(s, region, file).await,
            Self::Local(s) => s.open_blob(region, file).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::path::PathBuf;

    const JP: ServerRegion = ServerRegion::Jp;

    fn temp_dir() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("haruki_ingest_local_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("master")).unwrap();
        dir
    }

    fn source(root: &Path) -> LocalSource {
        std::fs::write(
            root.join("version.json"),
            r#"{"appVersion":"6.0.0","appHash":"h","dataVersion":"6.0.0.10","assetVersion":"6.0.0.9","cdnVersion":0}"#,
        )
        .unwrap();
        LocalSource::new([(
            JP,
            LocalDir {
                master_dir: root.join("master").to_string_lossy().into_owned(),
                version_path: root.join("version.json").to_string_lossy().into_owned(),
            },
        )])
    }

    /// Set a file's mtime, `secs` from now.
    fn set_mtime(path: &Path, secs: i64) {
        let now = std::time::SystemTime::now();
        let at = if secs >= 0 {
            now + std::time::Duration::from_secs(secs as u64)
        } else {
            now - std::time::Duration::from_secs(secs.unsigned_abs())
        };
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    /// The version file written after the files (a completed update).
    fn settle(root: &Path) {
        set_mtime(&root.join("version.json"), 0);
    }

    async fn read_all(reader: BlobReader) -> std::io::Result<Vec<u8>> {
        let mut reader = reader;
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            reader.read_to_end(&mut out).map(|_| out)
        })
        .await
        .unwrap()
    }

    /// The manifest is the registry's for the same directory (files,
    /// digests, contentHash, versions).
    #[tokio::test]
    async fn manifest_is_the_directory_the_registry_would_publish() {
        let root = temp_dir();
        let local = source(&root);
        assert!(
            local.current(JP).await.unwrap().is_none(),
            "empty: none yet"
        );
        std::fs::write(root.join("master/cards.json"), b"[{\"id\":1}]").unwrap();
        std::fs::write(root.join("master/events.json"), b"[]").unwrap();
        std::fs::write(root.join("master/notes.txt"), b"ignored").unwrap();
        settle(&root);
        let manifest = local.current(JP).await.unwrap().unwrap();
        let expected = build_master_manifest(
            JP,
            &local.dirs()[&JP].master_dir,
            &local.dirs()[&JP].version_path,
        )
        .unwrap();
        assert_eq!(manifest.content_hash, expected.content_hash);
        assert_eq!(manifest.data_version, "6.0.0.10");
        let names: Vec<&str> = manifest.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["cards.json", "events.json"]);
        assert_eq!(local.kind(), "local master directory");
        assert!(local.ready().await.is_ok());
        assert!(local.current(ServerRegion::Kr).await.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_missing_directory_or_version_file_is_an_error() {
        let root = temp_dir();
        let local = source(&root);
        std::fs::remove_file(root.join("version.json")).unwrap();
        std::fs::write(root.join("master/cards.json"), b"[]").unwrap();
        assert!(local.current(JP).await.is_err());
        std::fs::remove_dir_all(root.join("master")).unwrap();
        assert!(local.current(JP).await.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A listed file reads back whole; one changed or removed since the
    /// manifest is Gone (the run restarts from a new manifest).
    #[tokio::test]
    async fn files_read_back_and_changes_are_gone() {
        let root = temp_dir();
        let local = source(&root);
        let body = b"[{\"id\":1},{\"id\":2}]".to_vec();
        std::fs::write(root.join("master/cards.json"), &body).unwrap();
        std::fs::write(root.join("master/events.json"), b"[]").unwrap();
        settle(&root);
        let manifest = local.current(JP).await.unwrap().unwrap();
        let cards = manifest
            .files
            .iter()
            .find(|f| f.name == "cards.json")
            .unwrap();
        let reader = local.open_blob(JP, cards).await.unwrap();
        assert_eq!(read_all(reader).await.unwrap(), body);

        std::fs::write(root.join("master/cards.json"), b"[{\"id\":3}]").unwrap();
        let err = local.open_blob(JP, cards).await.err().unwrap();
        assert!(err.downcast_ref::<Gone>().is_some(), "{err:#}");
        let events = manifest
            .files
            .iter()
            .find(|f| f.name == "events.json")
            .unwrap();
        std::fs::remove_file(root.join("master/events.json")).unwrap();
        let err = local.open_blob(JP, events).await.err().unwrap();
        assert!(err.downcast_ref::<Gone>().is_some(), "{err:#}");

        let unsafe_name = MasterManifestFile {
            name: "../version.json".into(),
            size: 0,
            sha256: String::new(),
        };
        assert!(local.open_blob(JP, &unsafe_name).await.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A directory the producer is writing (or whose update stopped
    /// part-way) has a `*.json` newer than the version file: no manifest
    /// until the version file is written after it. Dot-files and other
    /// extensions do not count.
    #[tokio::test]
    async fn a_file_newer_than_the_version_file_is_not_settled() {
        let root = temp_dir();
        let local = source(&root);
        std::fs::write(root.join("master/cards.json"), b"[]").unwrap();
        std::fs::write(root.join("master/events.json"), b"[]").unwrap();
        set_mtime(&root.join("master/cards.json"), -120);
        set_mtime(&root.join("master/events.json"), -120);
        set_mtime(&root.join("version.json"), -60);
        assert!(local.current(JP).await.unwrap().is_some());

        // Ignored: temp files, dot-files, other extensions.
        for name in [".cards.0.tmp", ".hidden.json", "notes.txt"] {
            std::fs::write(root.join("master").join(name), b"x").unwrap();
        }
        assert!(local.current(JP).await.unwrap().is_some());

        // A new table renamed in: one version's cards, the other's events.
        std::fs::write(root.join("master/cards.json"), b"[{\"id\":1}]").unwrap();
        let err = local.current(JP).await.unwrap_err();
        let not_settled = err.downcast_ref::<NotSettled>().expect("NotSettled");
        assert!(not_settled.0.starts_with("cards.json is newer"), "{err:#}");
        assert!(err
            .to_string()
            .starts_with("master directory is not settled: "));
        // Still mixed after a failed update: the version file stays old.
        assert!(local.current(JP).await.is_err());

        // The update completes: the version file is written last.
        settle(&root);
        let manifest = local.current(JP).await.unwrap().unwrap();
        assert_eq!(manifest.files.len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The newest of several newer files is named.
    #[test]
    fn newer_than_names_the_newest_json() {
        let root = temp_dir();
        let dir = root.join("master");
        for (name, secs) in [("a.json", -30), ("b.json", -10), ("c.json", -300)] {
            std::fs::write(dir.join(name), b"[]").unwrap();
            set_mtime(&dir.join(name), secs);
        }
        let since = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let dir = dir.to_string_lossy().into_owned();
        assert_eq!(newer_than(&dir, since).unwrap().as_deref(), Some("b.json"));
        assert_eq!(
            newer_than(&dir, std::time::SystemTime::now()).unwrap(),
            None
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Without a version file there is nothing to settle against: the
    /// manifest is the directory as it is (`LocalSource::new` only).
    #[tokio::test]
    async fn no_version_path_skips_the_settle_check() {
        let root = temp_dir();
        std::fs::write(root.join("master/cards.json"), b"[]").unwrap();
        set_mtime(&root.join("master/cards.json"), 60);
        let local = LocalSource::new([(
            JP,
            LocalDir {
                master_dir: root.join("master").to_string_lossy().into_owned(),
                version_path: String::new(),
            },
        )]);
        let manifest = local.current(JP).await.unwrap().unwrap();
        assert_eq!(manifest.data_version, "");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Bytes other than the manifest's (a file rewritten in place while it
    /// is read) fail the read at its end.
    #[tokio::test]
    async fn the_reader_verifies_what_it_read() {
        let root = temp_dir();
        let path = root.join("master/cards.json");
        std::fs::write(&path, b"[1,2,3]").unwrap();
        let reader = BlobReader::from_file(std::fs::File::open(&path).unwrap(), &"0".repeat(64), 7);
        let err = read_all(reader).await.unwrap_err();
        assert!(err.to_string().contains("got 7 bytes"), "{err}");
        let reader = BlobReader::from_file(std::fs::File::open(&path).unwrap(), "x", 6);
        assert!(read_all(reader).await.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn from_config_needs_a_master_dir_and_version_path_for_every_region() {
        let config: Config = serde_yaml::from_str(
            "backend: {}\nservers:\n  jp: {master_dir: ./m/jp, version_path: ./v/jp.json}\n  en: {}\n  tw: {master_dir: ./m/tw}\n",
        )
        .unwrap();
        let local = LocalSource::from_config(&config, &[JP]).unwrap();
        assert_eq!(
            local.dirs()[&JP],
            LocalDir {
                master_dir: "./m/jp".into(),
                version_path: "./v/jp.json".into()
            }
        );
        let err = LocalSource::from_config(&config, &[JP, ServerRegion::En])
            .unwrap_err()
            .to_string();
        assert!(err.contains("servers.en.master_dir"), "{err}");
        let err = LocalSource::from_config(&config, &[ServerRegion::Tw])
            .unwrap_err()
            .to_string();
        assert!(err.contains("servers.tw.version_path"), "{err}");
        assert!(LocalSource::from_config(&config, &[ServerRegion::Cn]).is_err());
    }
}
