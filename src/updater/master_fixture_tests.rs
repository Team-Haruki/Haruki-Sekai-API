//! Byte-equality harness for the master decoder on real payloads.
//!
//! Reads private fixtures from `HARUKI_MASTER_FIXTURES_DIR` (never committed:
//! they hold the game's encrypted master data and its keys), decodes each
//! case's payloads with the production path (`MasterUpdater::
//! decode_master_payload`: the streaming decrypt, the table walk, Nuverse
//! restoration and compact tables) and compares the resulting master
//! directory byte for byte, and by `contentHash`, with the case's expected
//! directory. Layout and how to capture a case: `docs/master-fixtures.md`.
//!
//! `cargo test --release --lib updater::master::fixture_tests -- --ignored --nocapture`

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use super::MasterUpdater;
use crate::api::internal::{file_sha256, manifest_content_hash, MasterManifestFile};
use crate::client::SekaiClient;
use crate::config::{ServerConfig, ServerRegion};

const ENV: &str = "HARUKI_MASTER_FIXTURES_DIR";
/// Keep each decoded directory under this path instead of deleting it.
const KEEP_ENV: &str = "HARUKI_MASTER_FIXTURES_KEEP";

/// `<case>/case.json`.
#[derive(Debug, Deserialize)]
struct Case {
    /// `jp`, `en`, `tw`, `kr` or `cn`.
    region: String,
    /// The region's game API cipher (`servers.<region>.aes_*_hex`).
    aes_key_hex: String,
    aes_iv_hex: String,
    /// The separate master cipher, when the region has one.
    #[serde(default)]
    master_aes_key_hex: String,
    #[serde(default)]
    master_aes_iv_hex: String,
    /// Nuverse schema bundle the producer used, relative to the repository
    /// root or absolute (e.g. `Data/structures/6.4.0/nuverse_schema_bundle.json`).
    #[serde(default)]
    schema_bundle: String,
    /// Encrypted payloads relative to the case directory, in the order the
    /// producer decodes them (CP: the suite split paths in login order;
    /// Nuverse: the one master blob).
    payloads: Vec<String>,
    /// Files of `expected/` one dump does not produce (kept there by the
    /// two-dump prune rule, say). Left out of the file comparisons; part
    /// of the `content_hash` check.
    #[serde(default)]
    ignore_expected: Vec<String>,
    /// The registry's `contentHash` for this version, when known; checked
    /// against the decoded files plus the `ignore_expected` files (taken from
    /// `expected/`), which the producer's directory, and so its manifest,
    /// still held.
    #[serde(default)]
    content_hash: String,
}

/// `*.json` files of a master directory (what a manifest lists).
fn master_files(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json") && !name.starts_with('.'))
        .collect()
}

/// The `contentHash` of `names` in `dir` (the registry's formula).
fn content_hash(dir: &Path, names: &BTreeSet<String>) -> String {
    let files: BTreeMap<&String, &Path> = names.iter().map(|name| (name, dir)).collect();
    content_hash_of(&files)
}

/// The `contentHash` of files named by the keys, each read from its
/// directory; the name order of the map is the manifest's order.
fn content_hash_of(files: &BTreeMap<&String, &Path>) -> String {
    let files: Vec<MasterManifestFile> = files
        .iter()
        .map(|(name, dir)| {
            let path = dir.join(name);
            let meta = std::fs::metadata(&path).unwrap();
            MasterManifestFile {
                name: (*name).clone(),
                size: meta.len(),
                sha256: file_sha256(&path, &meta).unwrap(),
            }
        })
        .collect();
    manifest_content_hash(&files)
}

/// Where two byte strings first differ, with a little context.
fn first_difference(actual: &[u8], expected: &[u8]) -> String {
    let at = actual
        .iter()
        .zip(expected)
        .position(|(a, b)| a != b)
        .unwrap_or(actual.len().min(expected.len()));
    let window = |bytes: &[u8]| {
        let start = at.saturating_sub(40);
        let end = (at + 40).min(bytes.len());
        String::from_utf8_lossy(&bytes[start..end]).into_owned()
    };
    format!(
        "{} vs {} bytes, first difference at byte {at}:\n      got:      {:?}\n      expected: {:?}",
        actual.len(),
        expected.len(),
        window(actual),
        window(expected)
    )
}

async fn updater_for(case: &Case, region: ServerRegion, root: &Path) -> MasterUpdater {
    let mut config: ServerConfig = serde_yaml::from_str("{}").unwrap();
    config.aes_key_hex = case.aes_key_hex.clone();
    config.aes_iv_hex = case.aes_iv_hex.clone();
    config.master_aes_key_hex = case.master_aes_key_hex.clone();
    config.master_aes_iv_hex = case.master_aes_iv_hex.clone();
    config.account_dir = root.join("accounts").to_string_lossy().into_owned();
    config.version_path = root.join("version.json").to_string_lossy().into_owned();
    config.nuverse_schema_bundle_path = case.schema_bundle.clone();
    tokio::fs::create_dir_all(&config.account_dir)
        .await
        .unwrap();
    let schema = if case.schema_bundle.is_empty() {
        None
    } else {
        let path = Path::new(&case.schema_bundle);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
        };
        Some(crate::client::RegionSchema::fixed(
            region,
            Arc::new(SekaiClient::load_nuverse_schema_store(&path.to_string_lossy()).unwrap()),
        ))
    };
    let client = Arc::new(
        SekaiClient::new(
            region,
            config,
            None,
            None,
            SekaiClient::build_http_client(None).unwrap(),
            schema,
        )
        .await
        .unwrap(),
    );
    MasterUpdater::new(
        client.context().clone(),
        Box::new(super::LocalAccounts::new(client)),
        None,
        None,
        Vec::new(),
        None,
        crate::ingest_engine::DEFAULT_INGEST_CONCURRENCY,
    )
}

/// Decode one case; returns its problems (empty = byte-identical).
async fn run_case(case_dir: &Path) -> Vec<String> {
    let case: Case = serde_json::from_slice(
        &tokio::fs::read(case_dir.join("case.json"))
            .await
            .unwrap_or_else(|e| panic!("{}/case.json: {e}", case_dir.display())),
    )
    .unwrap_or_else(|e| panic!("{}/case.json: {e}", case_dir.display()));
    let region: ServerRegion = case.region.parse().unwrap();
    // HARUKI_MASTER_FIXTURES_KEEP=<dir>: leave the decoded directory at
    // <dir>/<case>/master (to diff the output of two schema bundles, say).
    let keep = std::env::var_os(KEEP_ENV).map(PathBuf::from);
    let root = match &keep {
        Some(keep) => keep.join(case_dir.file_name().unwrap_or_default()),
        None => {
            std::env::temp_dir().join(format!("haruki_master_fixture_{}", uuid::Uuid::new_v4()))
        }
    };
    // The kept directory is wiped first: never let that be a fixture case
    // (HARUKI_MASTER_FIXTURES_KEEP pointing at the fixtures directory).
    assert!(
        !root.join("case.json").exists(),
        "{KEEP_ENV} must be a directory of its own, not the fixtures directory: {} holds a case",
        root.display()
    );
    let _ = tokio::fs::remove_dir_all(&root).await;
    let out = root.join("master");
    tokio::fs::create_dir_all(&out).await.unwrap();
    let updater = updater_for(&case, region, &root).await;
    let mut produced = BTreeSet::new();
    let mut problems = Vec::new();
    for payload in &case.payloads {
        let path = case_dir.join(payload);
        match updater
            .decode_master_payload(&path, &out.to_string_lossy())
            .await
        {
            Ok(names) => produced.extend(names),
            Err(e) => problems.push(format!("decoding {payload} failed: {e}")),
        }
    }
    let written = master_files(&out);
    if written != produced {
        problems.push(format!(
            "reported files differ from files on disk: {:?}",
            written.symmetric_difference(&produced).collect::<Vec<_>>()
        ));
    }
    let expected_dir = case_dir.join("expected");
    let ignored: BTreeSet<String> = case.ignore_expected.iter().cloned().collect();
    let expected: BTreeSet<String> = master_files(&expected_dir)
        .difference(&ignored)
        .cloned()
        .collect();
    for name in written.difference(&expected) {
        problems.push(format!("{name}: produced, not expected"));
    }
    for name in expected.difference(&written) {
        problems.push(format!("{name}: expected, not produced"));
    }
    let mut compared = BTreeMap::new();
    for name in written.intersection(&expected) {
        let actual = tokio::fs::read(out.join(name)).await.unwrap();
        let wanted = tokio::fs::read(expected_dir.join(name)).await.unwrap();
        compared.insert(name.clone(), actual == wanted);
        if actual != wanted {
            problems.push(format!("{name}: {}", first_difference(&actual, &wanted)));
        }
    }
    let common: BTreeSet<String> = written.intersection(&expected).cloned().collect();
    let produced_hash = content_hash(&out, &written);
    if written == expected && produced_hash != content_hash(&expected_dir, &expected) {
        problems.push("contentHash differs from the expected directory's".to_string());
    }
    // The registry hashed the producer's whole directory: the files this
    // dump wrote plus the ones it kept from before (`ignore_expected`).
    let mut published: BTreeMap<&String, &Path> = ignored
        .iter()
        .filter(|name| expected_dir.join(name).is_file())
        .map(|name| (name, expected_dir.as_path()))
        .collect();
    published.extend(written.iter().map(|name| (name, out.as_path())));
    let published_hash = content_hash_of(&published);
    if !case.content_hash.is_empty() && published_hash != case.content_hash {
        problems.push(format!(
            "contentHash {published_hash} (decoded files plus ignore_expected) != \
             case.json content_hash {}",
            case.content_hash
        ));
    }
    println!(
        "{}: {} payload(s), {} file(s) produced, {}/{} identical, contentHash {produced_hash}",
        case_dir.display(),
        case.payloads.len(),
        written.len(),
        compared.values().filter(|same| **same).count(),
        common.len()
    );
    if keep.is_none() {
        let _ = tokio::fs::remove_dir_all(root).await;
    }
    problems
}

/// Every case directory under `HARUKI_MASTER_FIXTURES_DIR` (any directory
/// holding a `case.json`) must decode to exactly its `expected/` bytes.
#[tokio::test]
#[ignore] // Needs private fixtures: HARUKI_MASTER_FIXTURES_DIR (docs/master-fixtures.md)
async fn decoded_master_matches_real_fixtures() {
    let Some(base) = std::env::var_os(ENV).map(PathBuf::from) else {
        println!("{ENV} is not set; skipping the master byte-equality harness");
        return;
    };
    let mut cases: Vec<PathBuf> = std::fs::read_dir(&base)
        .unwrap_or_else(|e| panic!("{}: {e}", base.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("case.json").is_file())
        .collect();
    cases.sort();
    assert!(
        !cases.is_empty(),
        "no <case>/case.json under {}",
        base.display()
    );
    let mut failures = Vec::new();
    for case in &cases {
        for problem in run_case(case).await {
            failures.push(format!("{}: {problem}", case.display()));
        }
    }
    assert!(
        failures.is_empty(),
        "{} problem(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The harness itself, on a synthetic case built with a test key: one CP
/// payload decoded into the expected bytes, then a broken expectation
/// reported precisely.
#[tokio::test]
async fn harness_compares_bytes_and_content_hash() {
    const KEY: &str = "00112233445566778899aabbccddeeff";
    const IV: &str = "ffeeddccbbaa99887766554433221100";
    let case_dir =
        std::env::temp_dir().join(format!("haruki_fixture_case_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(case_dir.join("payloads")).unwrap();
    std::fs::write(
        case_dir.join("payloads/split-0.bin"),
        sekai_crypto::SekaiCryptor::from_hex(KEY, IV)
            .unwrap()
            .pack(&serde_json::json!({"cards": [{"id": 1, "name": "a"}], "musics": []}))
            .unwrap(),
    )
    .unwrap();
    std::fs::write(
        case_dir.join("case.json"),
        serde_json::json!({
            "region": "jp",
            "aes_key_hex": KEY,
            "aes_iv_hex": IV,
            "payloads": ["payloads/split-0.bin"],
            "ignore_expected": ["stale.json"],
        })
        .to_string(),
    )
    .unwrap();
    // Produce the expected directory with the decoder once, then check that
    // a second run matches it and that a changed byte is caught.
    let expected = case_dir.join("expected");
    std::fs::create_dir_all(&expected).unwrap();
    std::fs::write(expected.join("stale.json"), "[]").unwrap();
    let problems = run_case(&case_dir).await;
    assert_eq!(problems.len(), 2, "{problems:?}");
    let root = std::env::temp_dir().join(format!("haruki_fixture_out_{}", uuid::Uuid::new_v4()));
    let case: Case =
        serde_json::from_slice(&std::fs::read(case_dir.join("case.json")).unwrap()).unwrap();
    let updater = updater_for(&case, ServerRegion::Jp, &root).await;
    updater
        .decode_master_payload(
            &case_dir.join("payloads/split-0.bin"),
            &expected.to_string_lossy(),
        )
        .await
        .unwrap();
    assert_eq!(run_case(&case_dir).await, Vec::<String>::new());

    // The registry's contentHash covers the kept file too: it matches over
    // the decoded files plus `ignore_expected`, and a wrong one is reported.
    let with_hash = |content_hash: &str| {
        let mut case: serde_json::Value =
            serde_json::from_slice(&std::fs::read(case_dir.join("case.json")).unwrap()).unwrap();
        case["content_hash"] = content_hash.into();
        std::fs::write(case_dir.join("case.json"), case.to_string()).unwrap();
    };
    let published = content_hash(&expected, &master_files(&expected));
    assert_ne!(
        published,
        content_hash(
            &expected,
            &["cards.json".to_string(), "musics.json".to_string()].into()
        ),
        "stale.json is part of the published hash"
    );
    with_hash(&published);
    assert_eq!(run_case(&case_dir).await, Vec::<String>::new());
    with_hash(&"0".repeat(64));
    let problems = run_case(&case_dir).await;
    assert!(
        problems.len() == 1 && problems[0].contains("!= case.json content_hash"),
        "{problems:?}"
    );
    with_hash("");

    let cards = expected.join("cards.json");
    let mut bytes = std::fs::read(&cards).unwrap();
    let last = bytes.len() - 2;
    bytes[last] = b'X';
    std::fs::write(&cards, bytes).unwrap();
    let problems = run_case(&case_dir).await;
    assert!(
        problems.len() == 2
            && problems[0].starts_with("cards.json: ")
            && problems[0].contains("first difference at byte")
            && problems[1].starts_with("contentHash differs"),
        "{problems:?}"
    );
    let _ = std::fs::remove_dir_all(root);
    std::fs::remove_dir_all(case_dir).unwrap();
}
