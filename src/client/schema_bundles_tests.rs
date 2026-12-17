use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::*;
use crate::client::version_state::DataVersions;
use crate::client::{RegionContext, VersionEvent, VersionState};
use crate::telemetry::{names, testing};
use crate::test_support::{restored_field, write_schema_set};

fn temp_dir() -> PathBuf {
    let path = std::env::temp_dir().join(format!("haruki_schema_sets_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn config(yaml: &str) -> ServerConfig {
    serde_yaml::from_str(yaml).unwrap()
}

fn repo(path: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(path)
        .to_string_lossy()
        .into_owned()
}

fn entry(dir_name: &str, game_version: &str, source_region: &str) -> CatalogEntry {
    CatalogEntry {
        dir_name: dir_name.to_string(),
        bundle_path: PathBuf::from(dir_name).join(BUNDLE_FILE),
        manifest: BundleManifest {
            game_version: game_version.to_string(),
            source_region: source_region.to_string(),
            ..BundleManifest::default()
        },
        version: version_parts(game_version),
        minor: minor_version(game_version).unwrap(),
    }
}

fn chosen(entries: &[CatalogEntry], region: ServerRegion, version: Option<&str>) -> String {
    select_bundle(entries, region, version.and_then(minor_version))
        .unwrap()
        .dir_name
        .clone()
}

#[test]
fn versions_parse_to_major_minor() {
    assert_eq!(minor_version("6.4.0.9"), Some((6, 4)));
    assert_eq!(minor_version(" 6.10 "), Some((6, 10)));
    assert_eq!(minor_version("6"), None);
    assert_eq!(minor_version(""), None);
    assert_eq!(minor_version("x.4.0"), None);
    assert_eq!(version_parts("6.4.1.20"), [6, 4, 1, 20]);
    assert_eq!(version_parts("6.4.beta"), [6, 4]);
}

#[test]
fn selection_prefers_the_data_major_minor_then_the_newest_older_one() {
    let entries = [
        entry("6.0.0", "6.0.0", "cn"),
        entry("6.4.0", "6.4.0", "cn"),
        entry("6.4.1", "6.4.1", "cn"),
        entry("7.0.0", "7.0.0", "cn"),
    ];
    let cn = ServerRegion::Cn;
    // The data's own major.minor, highest patch.
    assert_eq!(chosen(&entries, cn, Some("6.4.0.9")), "6.4.1");
    assert_eq!(chosen(&entries, cn, Some("7.0.0.1")), "7.0.0");
    // None for it: the newest not newer than the data (stale).
    assert_eq!(chosen(&entries, cn, Some("6.5.0.1")), "6.4.1");
    assert_eq!(chosen(&entries, cn, Some("6.3.0.1")), "6.0.0");
    assert_eq!(chosen(&entries, cn, Some("8.1.0")), "7.0.0");
    // Every set newer than the data: the oldest.
    assert_eq!(chosen(&entries, cn, Some("5.9.0.1")), "6.0.0");
    // Unknown version: the newest.
    assert_eq!(chosen(&entries, cn, None), "7.0.0");
    assert_eq!(chosen(&entries, cn, Some("garbage")), "7.0.0");
    assert!(select_bundle(&[], cn, Some((6, 4))).is_none());
}

#[test]
fn selection_prefers_the_regions_own_client_then_is_deterministic() {
    let entries = [
        entry("6.4.0-cn", "6.4.0", "cn"),
        entry("6.4.0-tw", "6.4.0", "tw"),
        entry("6.4.1-cn", "6.4.1", "cn"),
    ];
    // Within the major.minor, the region's own set beats a higher patch.
    assert_eq!(
        chosen(&entries, ServerRegion::Tw, Some("6.4.0.3")),
        "6.4.0-tw"
    );
    // No own set: the highest gameVersion.
    assert_eq!(
        chosen(&entries, ServerRegion::Kr, Some("6.4.0.3")),
        "6.4.1-cn"
    );
    // Equal versions and sources: the last name, whatever the order given.
    let mut twins = vec![entry("b", "6.4.0", "cn"), entry("a", "6.4.0", "cn")];
    assert_eq!(chosen(&twins, ServerRegion::Kr, Some("6.4.0")), "b");
    twins.reverse();
    assert_eq!(chosen(&twins, ServerRegion::Kr, Some("6.4.0")), "b");
}

#[test]
fn scanning_skips_what_is_not_a_bundle_set() {
    let dir = temp_dir();
    write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    write_schema_set(&dir, "6.0.0", "6.0.0", "cn", "a");
    // No major.minor, unreadable manifest, no bundle, no manifest, a file.
    write_schema_set(&dir, "odd", "latest", "cn", "x");
    let broken = dir.join("broken");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join(MANIFEST_FILE), "{").unwrap();
    std::fs::write(broken.join(BUNDLE_FILE), "{}").unwrap();
    let no_bundle = write_schema_set(&dir, "no-bundle", "6.5.0", "cn", "c");
    std::fs::remove_file(no_bundle).unwrap();
    let no_manifest = write_schema_set(&dir, "no-manifest", "6.6.0", "cn", "d");
    std::fs::remove_file(no_manifest.with_file_name(MANIFEST_FILE)).unwrap();
    std::fs::write(dir.join(BUNDLE_FILE), "{}").unwrap();
    std::fs::create_dir_all(dir.join("empty")).unwrap();

    let entries = scan_bundles(&dir).unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.dir_name.as_str()).collect();
    assert_eq!(names, ["6.0.0", "6.4.0"]);
    assert_eq!(entries[1].manifest.source_region, "cn");
    assert!(scan_bundles(&dir.join("missing")).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_committed_structures_directory_is_a_bundles_directory() {
    let dir = PathBuf::from(repo("Data/structures"));
    let names: Vec<String> = scan_bundles(&dir)
        .unwrap()
        .into_iter()
        .map(|e| e.dir_name)
        .collect();
    assert_eq!(names, ["6.0.0", "6.4.0"]);
    for (version, set) in [
        ("6.4.0.9", "6.4.0"),
        ("6.0.0.48", "6.0.0"),
        ("6.3.0.1", "6.0.0"),
        ("6.5.0.1", "6.4.0"),
    ] {
        let schema = RegionSchema::open_dir(ServerRegion::Kr, dir.clone(), Some(version)).unwrap();
        assert_eq!(
            schema.bundle_path(),
            dir.join(set).join(BUNDLE_FILE),
            "{version}"
        );
        assert_eq!(schema.game_version().as_deref(), Some(set));
        assert!(schema.is_versioned());
    }
}

#[test]
fn an_explicit_file_is_loaded_as_before_with_its_manifest_version() {
    let file = repo("Data/structures/6.4.0/nuverse_schema_bundle.json");
    let cn = config(&format!("nuverse_schema_bundle_path: {file:?}"));
    let schema = RegionSchema::open(ServerRegion::Cn, &cn).unwrap().unwrap();
    assert!(!schema.is_versioned());
    assert_eq!(schema.bundle_path(), PathBuf::from(&file));
    assert_eq!(schema.game_version().as_deref(), Some("6.4.0"));
    // Regions on one file share one store.
    let tw = RegionSchema::open(ServerRegion::Tw, &cn).unwrap().unwrap();
    assert!(Arc::ptr_eq(&schema.store(), &tw.store()));

    // The legacy root copy has no manifest next to it: version unknown.
    let root = config(&format!(
        "nuverse_schema_bundle_path: {:?}",
        repo("Data/structures/nuverse_schema_bundle.json")
    ));
    let schema = RegionSchema::open(ServerRegion::Kr, &root)
        .unwrap()
        .unwrap();
    assert_eq!(schema.game_version(), None);

    // A manifest that describes another file is not this file's version.
    let dir = temp_dir();
    let bundle = write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "a");
    std::fs::write(&bundle, b"{\"schemas\": [], \"master\": {}, \"api\": []}").unwrap();
    let schema = RegionSchema::open_file(ServerRegion::Cn, &bundle).unwrap();
    assert_eq!(schema.game_version(), None);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn what_is_configured_decides_the_mode() {
    let structures = repo("Data/structures");
    // CP regions restore nothing; an empty path and no directory: no bundle.
    let jp = config(&format!("nuverse_schema_bundles_dir: {structures:?}"));
    assert!(RegionSchema::open(ServerRegion::Jp, &jp).unwrap().is_none());
    assert!(
        RegionSchema::open(ServerRegion::Cn, &config("nuverse_schema_bundle_path: ''"))
            .unwrap()
            .is_none()
    );
    // The path naming a directory, or the directory key (which wins).
    for yaml in [
        format!("nuverse_schema_bundle_path: {structures:?}"),
        format!(
            "nuverse_schema_bundle_path: /missing/file.json\nnuverse_schema_bundles_dir: {structures:?}"
        ),
    ] {
        let schema = RegionSchema::open(ServerRegion::Cn, &config(&yaml))
            .unwrap()
            .unwrap();
        assert!(schema.is_versioned(), "{yaml}");
        // No version file: the newest set.
        assert_eq!(schema.game_version().as_deref(), Some("6.4.0"));
    }
    // A missing file, a directory without a set: the region cannot start.
    assert!(RegionSchema::open(
        ServerRegion::Cn,
        &config("nuverse_schema_bundle_path: /missing/schema.json")
    )
    .is_err());
    let empty = temp_dir();
    assert!(RegionSchema::open(
        ServerRegion::Cn,
        &config(&format!("nuverse_schema_bundles_dir: {empty:?}"))
    )
    .is_err());
    std::fs::remove_dir_all(empty).unwrap();
}

#[test]
fn the_first_choice_follows_the_version_file() {
    let dir = temp_dir();
    write_schema_set(&dir, "6.0.0", "6.0.0", "cn", "a");
    write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    let version_path = dir.join("version.json");
    let yaml = format!(
        "nuverse_schema_bundles_dir: {dir:?}\nversion_path: {:?}",
        version_path
    );
    let field = |version: &str| {
        std::fs::write(&version_path, version).unwrap();
        let schema = RegionSchema::open(ServerRegion::Tw, &config(&yaml))
            .unwrap()
            .unwrap();
        restored_field(&schema.store())
    };
    assert_eq!(
        field(r#"{"dataVersion": "6.0.0.48", "appVersion": "6.4.1"}"#),
        "a"
    );
    // No data version yet: the app version.
    assert_eq!(field(r#"{"dataVersion": "", "appVersion": "6.4.1"}"#), "b");
    assert_eq!(field(r#"{"dataVersion": "", "appVersion": "6.0.2"}"#), "a");
    // Neither, or no readable file: the newest.
    assert_eq!(field(r#"{"appHash": "x"}"#), "b");
    assert_eq!(field("not json"), "b");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_new_major_minor_reselects_and_a_failure_keeps_the_loaded_bundle() {
    let capture = testing::capture();
    let reloads = |result: &str| {
        capture.counter(
            names::NUVERSE_SCHEMA_RELOADS,
            &[("region", "cn"), ("result", result)],
        )
    };
    let dir = temp_dir();
    write_schema_set(&dir, "6.0.0", "6.0.0", "cn", "a");
    write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    let schema = RegionSchema::open_dir(ServerRegion::Cn, dir.clone(), Some("6.0.0.48")).unwrap();
    assert_eq!(restored_field(&schema.store()), "a");

    // Same major.minor, unknown or unparsable: nothing is rescanned.
    for version in [Some("6.0.0.49"), None, Some("x")] {
        assert_eq!(restored_field(&schema.store_for(version).await), "a");
    }
    assert_eq!(reloads("kept") + reloads("switched"), 0);

    // The data moves to 6.4: the 6.4 set from now on.
    assert_eq!(
        restored_field(&schema.store_for(Some("6.4.0.1")).await),
        "b"
    );
    assert_eq!(restored_field(&schema.store()), "b");
    assert_eq!(schema.game_version().as_deref(), Some("6.4.0"));
    assert_eq!(reloads("switched"), 1);
    assert_eq!(
        capture.gauge(
            names::NUVERSE_SCHEMA_BUNDLE,
            &[("region", "cn"), ("game_version", "6.4.0")]
        ),
        Some(1.0)
    );
    assert_eq!(
        capture.gauge(
            names::NUVERSE_SCHEMA_BUNDLE,
            &[("region", "cn"), ("game_version", "6.0.0")]
        ),
        Some(0.0)
    );

    // 6.5 without a 6.5 set: the scan keeps 6.4 (stale).
    assert_eq!(
        restored_field(&schema.store_for(Some("6.5.0.1")).await),
        "b"
    );
    assert_eq!(reloads("kept"), 1);
    assert_eq!(
        capture.gauge(names::NUVERSE_SCHEMA_STALE, &[("region", "cn")]),
        Some(1.0)
    );

    // A set dropped in later is found when the version moves again; a
    // broken one is not loaded, the loaded bundle stays and the failure is
    // not retried within the minute.
    let broken = write_schema_set(&dir, "6.6.0", "6.6.0", "cn", "c");
    std::fs::write(&broken, "{").unwrap();
    for _ in 0..3 {
        assert_eq!(
            restored_field(&schema.store_for(Some("6.6.0.1")).await),
            "b"
        );
    }
    assert_eq!(reloads("failed"), 1);
    write_schema_set(&dir, "6.7.0", "6.7.0", "cn", "d");
    assert_eq!(
        restored_field(&schema.store_for(Some("6.7.0.2")).await),
        "d"
    );
    assert_eq!(
        capture.gauge(names::NUVERSE_SCHEMA_STALE, &[("region", "cn")]),
        Some(0.0)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_fixed_bundle_behind_the_data_is_reported_stale() {
    let capture = testing::capture();
    let stale = || capture.gauge(names::NUVERSE_SCHEMA_STALE, &[("region", "kr")]);
    let file = repo("Data/structures/6.0.0/nuverse_schema_bundle.json");
    let schema = RegionSchema::open_file(ServerRegion::Kr, Path::new(&file)).unwrap();
    let loaded = schema.store();
    assert_eq!(
        capture.gauge(
            names::NUVERSE_SCHEMA_BUNDLE,
            &[("region", "kr"), ("game_version", "6.0.0")]
        ),
        Some(1.0)
    );
    assert_eq!(stale(), None, "nothing judged before a version is seen");
    let restored = schema.store_for(Some("6.4.0.9")).await;
    // A fixed bundle is never swapped, only reported.
    assert!(Arc::ptr_eq(&restored, &loaded));
    assert_eq!(stale(), Some(1.0));
    schema.store_for(Some("6.0.0.48")).await;
    assert_eq!(stale(), Some(0.0));
    // Newer than the data is not stale.
    schema.store_for(Some("5.9.0.1")).await;
    assert_eq!(stale(), Some(0.0));

    // Unknown bundle version: never stale.
    let fixed = RegionSchema::fixed(ServerRegion::Tw, loaded);
    fixed.store_for(Some("9.9.0")).await;
    assert_eq!(
        capture.gauge(names::NUVERSE_SCHEMA_STALE, &[("region", "tw")]),
        Some(0.0)
    );
}

#[tokio::test]
async fn the_region_context_restores_with_the_bundle_of_the_version_it_sends() {
    let dir = temp_dir();
    write_schema_set(&dir, "6.0.0", "6.0.0", "cn", "a");
    write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    let version_path = dir.join("version.json");
    std::fs::write(
        &version_path,
        r#"{"appVersion":"6.0.2","appHash":"h","dataVersion":"6.0.0.48","assetVersion":"6.0.0.1"}"#,
    )
    .unwrap();
    let config = config(&format!(
        "nuverse_schema_bundles_dir: {dir:?}\nversion_path: {version_path:?}\n\
         aes_key_hex: 00112233445566778899aabbccddeeff\naes_iv_hex: ffeeddccbbaa99887766554433221100"
    ));
    let state = Arc::new(VersionState::for_server(ServerRegion::Cn, &config));
    state.load().await.unwrap();
    let schema = RegionSchema::open(ServerRegion::Cn, &config).unwrap();
    let ctx = RegionContext::new(
        ServerRegion::Cn,
        config,
        reqwest::Client::new(),
        schema,
        state.clone(),
    )
    .unwrap();
    assert_eq!(ctx.identity_version().as_deref(), Some("6.0.0.48"));
    assert_eq!(restored_field(&ctx.schema_for(None).await.unwrap()), "a");
    // A login reports 6.4 data: API answers restore with the 6.4 set.
    state
        .apply(VersionEvent::LoginSupplied(DataVersions {
            data_version: "6.4.0.2".to_string(),
            asset_version: String::new(),
        }))
        .await
        .unwrap();
    assert_eq!(restored_field(&ctx.schema_for(None).await.unwrap()), "b");
    assert_eq!(restored_field(&ctx.schema().unwrap()), "b");
    // A master version names its own data version; empty: the headers'.
    assert_eq!(
        restored_field(&ctx.schema_for(Some("6.0.0.50")).await.unwrap()),
        "a"
    );
    assert_eq!(
        restored_field(&ctx.schema_for(Some("")).await.unwrap()),
        "b"
    );
    std::fs::remove_dir_all(dir).unwrap();
}
