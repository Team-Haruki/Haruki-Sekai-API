//! Master manifests (what a region's master directory holds), their content
//! hash, and the master bundle (tar) format shared by the owner node's
//! `/internal/master/*` endpoints, the syncer, the registry and the ingest.

use std::path::Path;

use crate::version::VersionInfo;
use crate::{CoreError, ServerRegion};

/// Name of the tar entry carrying the owner's version file. Uses characters
/// that can never collide with a master table name.
pub const BUNDLE_VERSION_ENTRY: &str = "__haruki_version__.json";

/// One master file as listed by the manifest.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MasterManifestFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// What a region's master directory currently holds: the version identity
/// (as the version file records it) plus every `*.json` with its size and
/// SHA-256. Consumers and the master data manager use it to decide whether
/// to pull and which files changed, without downloading the bundle.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MasterManifest {
    pub server: String,
    pub app_version: String,
    pub app_hash: String,
    pub data_version: String,
    pub asset_version: String,
    pub asset_hash: String,
    pub cdn_version: i32,
    pub generated_at: String,
    /// SHA-256 over the `name:sha256` lines of `files`: identifies the file
    /// set independently of when it was published. Immutable manifest and
    /// blob URLs key on it.
    #[serde(default)]
    pub content_hash: String,
    /// HEAD of the git repository the master directory lives in, when it is
    /// one (the five region mirrors are). The version reference consumers
    /// pin; `None` outside a repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    pub files: Vec<MasterManifestFile>,
}

/// Body of the `master-updated` webhook (`POST /internal/master-updated`),
/// as the API node reads it and an owner sends it. The registry's fan-out
/// adds fields; receivers must re-read `current` rather than trust them.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MasterUpdatedNotice {
    pub server: String,
    #[serde(default)]
    pub data_version: String,
}

/// Digest of a manifest's file set (names and digests only), independent of
/// the manifest's timestamp and version fields.
pub fn manifest_content_hash(files: &[MasterManifestFile]) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    for file in files {
        hasher.update(file.name.as_bytes());
        hasher.update(b":");
        hasher.update(file.sha256.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

/// `git rev-parse HEAD` for the repository containing `master_dir`, if any.
fn git_head_of(master_dir: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(master_dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let head = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (head.len() == 40 && head.chars().all(|c| c.is_ascii_hexdigit())).then_some(head)
}

/// Digest cache keyed by path and validated by (mtime, size), so a manifest
/// request only hashes files that changed since the last one. Process-wide:
/// master directories are few and their entries change only on updates.
type DigestCache =
    std::collections::HashMap<std::path::PathBuf, (std::time::SystemTime, u64, String)>;
static DIGEST_CACHE: std::sync::LazyLock<parking_lot::Mutex<DigestCache>> =
    std::sync::LazyLock::new(Default::default);

/// SHA-256 of a master file, served from the (mtime, size)-validated cache.
pub fn file_sha256(path: &Path, meta: &std::fs::Metadata) -> Result<String, CoreError> {
    use sha2::Digest as _;
    let key = (meta.modified()?, meta.len());
    if let Some((mtime, len, digest)) = DIGEST_CACHE.lock().get(path) {
        if (*mtime, *len) == key {
            return Ok(digest.clone());
        }
    }
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    // digest 0.11 dropped the `io::Write` impl, so feed the hasher by hand.
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hex::encode(hasher.finalize());
    DIGEST_CACHE
        .lock()
        .insert(path.to_path_buf(), (key.0, key.1, digest.clone()));
    Ok(digest)
}

/// Build the manifest for `master_dir` (blocking: hashes changed files).
pub fn build_master_manifest(
    region: ServerRegion,
    master_dir: &str,
    version_path: &str,
) -> Result<MasterManifest, CoreError> {
    let version: VersionInfo = if version_path.is_empty() {
        Default::default()
    } else {
        let data =
            std::fs::read(version_path).map_err(|e| CoreError::Io(format!("version file: {e}")))?;
        sonic_rs::from_slice(&data).map_err(|e| CoreError::Parse(format!("version file: {e}")))?
    };
    let mut entries: Vec<(String, std::path::PathBuf, std::fs::Metadata)> = Vec::new();
    for entry in std::fs::read_dir(master_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // Follow symlinks so the manifest describes the same files the bundle
        // archives (`build_master_tar` uses `Path::is_file`, which follows).
        let meta = std::fs::metadata(entry.path())?;
        if !meta.is_file() || !name.ends_with(".json") || name.starts_with('.') {
            continue;
        }
        entries.push((name, entry.path(), meta));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let files = entries
        .iter()
        .map(|(name, path, meta)| {
            Ok(MasterManifestFile {
                name: name.clone(),
                size: meta.len(),
                sha256: file_sha256(path, meta)?,
            })
        })
        .collect::<Result<Vec<_>, CoreError>>()?;
    Ok(MasterManifest {
        server: region.as_str().to_string(),
        app_version: version.app_version,
        app_hash: version.app_hash,
        data_version: version.data_version,
        asset_version: version.asset_version,
        asset_hash: version.asset_hash,
        cdn_version: version.cdn_version,
        generated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        content_hash: manifest_content_hash(&files),
        git_commit: git_head_of(master_dir),
        files,
    })
}

/// Tar up every `*.json` in `master_dir` (flat, no directories) plus the
/// version file under `BUNDLE_VERSION_ENTRY`, writing to `out_path`.
pub fn build_master_tar(
    master_dir: &str,
    version_path: &str,
    out_path: &Path,
) -> Result<(), CoreError> {
    let file = std::fs::File::create(out_path)?;
    let mut builder = tar::Builder::new(std::io::BufWriter::new(file));
    let mut count = 0usize;
    for entry in std::fs::read_dir(master_dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !path.is_file() || !name.ends_with(".json") || name.starts_with('.') {
            continue;
        }
        builder.append_path_with_name(&path, &name)?;
        count += 1;
    }
    if count == 0 {
        return Err(CoreError::NotFound("master directory is empty".to_string()));
    }
    if !version_path.is_empty() && Path::new(version_path).is_file() {
        builder.append_path_with_name(version_path, BUNDLE_VERSION_ENTRY)?;
    }
    let writer = builder.into_inner()?;
    use std::io::Write;
    writer
        .into_inner()
        .map_err(|e| CoreError::Io(e.to_string()))?
        .flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("sekai_core_manifest_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn sha256_hex(data: &[u8]) -> String {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(data))
    }

    // The content hash is part of the registry's contract (immutable
    // `manifests/{hash}` URLs): SHA-256 over `name:sha256\n` lines in order.
    #[test]
    fn content_hash_formula_is_pinned() {
        assert_eq!(manifest_content_hash(&[]), sha256_hex(b""));
        let files = vec![
            MasterManifestFile {
                name: "a.json".into(),
                size: 1,
                sha256: "aa".into(),
            },
            MasterManifestFile {
                name: "b.json".into(),
                size: 2,
                sha256: "bb".into(),
            },
        ];
        assert_eq!(
            manifest_content_hash(&files),
            sha256_hex(b"a.json:aa\nb.json:bb\n")
        );
    }

    #[test]
    fn manifest_wire_shape() {
        let manifest: MasterManifest = serde_json::from_str(
            r#"{"server":"jp","appVersion":"a","appHash":"h","dataVersion":"d","assetVersion":"v",
                "assetHash":"ah","cdnVersion":3,"generatedAt":"t","files":[{"name":"x.json","size":1,"sha256":"s"}]}"#,
        )
        .unwrap();
        assert_eq!(manifest.content_hash, "");
        assert_eq!(manifest.git_commit, None);
        assert_eq!(
            serde_json::to_string(&manifest).unwrap(),
            r#"{"server":"jp","appVersion":"a","appHash":"h","dataVersion":"d","assetVersion":"v","assetHash":"ah","cdnVersion":3,"generatedAt":"t","contentHash":"","files":[{"name":"x.json","size":1,"sha256":"s"}]}"#
        );
    }

    #[test]
    fn builds_manifest_and_reports_version_file_errors() {
        let root = temp_dir();
        let master = root.join("master");
        std::fs::create_dir_all(&master).unwrap();
        std::fs::write(master.join("cards.json"), "[1]").unwrap();
        std::fs::write(master.join(".tmp.json"), "[]").unwrap();
        std::fs::write(master.join("note.txt"), "x").unwrap();
        let version = root.join("version.json");
        let master_dir = master.to_str().unwrap();

        let missing =
            build_master_manifest(ServerRegion::Jp, master_dir, version.to_str().unwrap());
        assert!(matches!(missing, Err(CoreError::Io(m)) if m.starts_with("version file: ")));
        std::fs::write(&version, "not json").unwrap();
        let invalid =
            build_master_manifest(ServerRegion::Jp, master_dir, version.to_str().unwrap());
        assert!(matches!(invalid, Err(CoreError::Parse(m)) if m.starts_with("version file: ")));

        let manifest = build_master_manifest(ServerRegion::Tw, master_dir, "").unwrap();
        assert_eq!(manifest.server, "tw");
        assert_eq!(manifest.data_version, "");
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.files[0].name, "cards.json");
        assert_eq!(manifest.files[0].size, 3);
        assert_eq!(manifest.files[0].sha256, sha256_hex(b"[1]"));
        assert_eq!(
            manifest.content_hash,
            manifest_content_hash(&manifest.files)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn builds_master_tar_with_version_entry() {
        let root = temp_dir();
        let master = root.join("master");
        std::fs::create_dir_all(&master).unwrap();
        let out = root.join("bundle.tar");
        let version = root.join("version.json");
        assert_eq!(
            build_master_tar(master.to_str().unwrap(), version.to_str().unwrap(), &out),
            Err(CoreError::NotFound("master directory is empty".to_string()))
        );
        std::fs::write(master.join("data.json"), "[]").unwrap();
        std::fs::write(master.join(".hidden.json"), "[]").unwrap();
        std::fs::write(master.join("note.txt"), "ignored").unwrap();
        std::fs::write(&version, "{}").unwrap();
        build_master_tar(master.to_str().unwrap(), version.to_str().unwrap(), &out).unwrap();

        let mut names: Vec<String> = tar::Archive::new(std::fs::File::open(&out).unwrap())
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![BUNDLE_VERSION_ENTRY.to_string(), "data.json".to_string()]
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
