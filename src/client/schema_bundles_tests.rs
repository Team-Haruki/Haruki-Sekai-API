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
    assert_eq!(names, ["6.0.0", "6.4.0", "6.4.0-r2"]);
    // 6.4.0-r2 (SuiteMaster keys) shares 6.4.0's gameVersion and source region,
    // so the later directory name wins within 6.4.
    for (version, set, game_version) in [
        ("6.4.0.9", "6.4.0-r2", "6.4.0"),
        ("6.0.0.48", "6.0.0", "6.0.0"),
        ("6.3.0.1", "6.0.0", "6.0.0"),
        ("6.5.0.1", "6.4.0-r2", "6.4.0"),
    ] {
        let schema = RegionSchema::open_dir(ServerRegion::Kr, dir.clone(), Some(version)).unwrap();
        assert_eq!(
            schema.bundle_path(),
            dir.join(set).join(BUNDLE_FILE),
            "{version}"
        );
        assert_eq!(schema.game_version().as_deref(), Some(game_version));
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

    // The legacy root copy has no manifest next to it, but a committed set
    // names its digest: it is that set's version.
    let root = config(&format!(
        "nuverse_schema_bundle_path: {:?}",
        repo("Data/structures/nuverse_schema_bundle.json")
    ));
    let schema = RegionSchema::open(ServerRegion::Kr, &root)
        .unwrap()
        .unwrap();
    assert_eq!(schema.game_version().as_deref(), Some("6.0.0"));

    // A renamed copy elsewhere (the standby's /runtime/schema.json): the
    // committed set it was copied from.
    let dir = temp_dir();
    let copy = dir.join("schema.json");
    std::fs::copy(&file, &copy).unwrap();
    let known = PathBuf::from(repo("Data/structures"));
    let schema = RegionSchema::open_file_with(ServerRegion::Cn, &copy, &[&known]).unwrap();
    assert_eq!(schema.game_version().as_deref(), Some("6.4.0"));
    // Through the image's relative Data/structures too (tests run from the
    // package root, the image from /app).
    let schema = RegionSchema::open_file(ServerRegion::Cn, &copy).unwrap();
    assert_eq!(schema.game_version().as_deref(), Some("6.4.0"));
    // Nothing names its digest: unknown.
    let schema = RegionSchema::open_file_with(ServerRegion::Cn, &copy, &[]).unwrap();
    assert_eq!(schema.game_version(), None);
    std::fs::remove_dir_all(dir).unwrap();

    // A manifest that describes another file is not this file's version.
    let dir = temp_dir();
    let bundle = write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "a");
    std::fs::write(&bundle, b"{\"schemas\": [], \"master\": {}, \"api\": []}").unwrap();
    let schema = RegionSchema::open_file(ServerRegion::Cn, &bundle).unwrap();
    assert_eq!(schema.game_version(), None);
    // A set in the file's own directory that names it does.
    let loose = dir.join("loose.json");
    std::fs::copy(write_schema_set(&dir, "6.5.0", "6.5.0", "cn", "b"), &loose).unwrap();
    let schema = RegionSchema::open_file_with(ServerRegion::Cn, &loose, &[]).unwrap();
    assert_eq!(schema.game_version().as_deref(), Some("6.5.0"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn the_default_bundle_path_is_judged_as_the_6_0_set() {
    let capture = testing::capture();
    // No path configured: the default root copy (relative, as in the image).
    let default = config("{}");
    assert_eq!(
        default.nuverse_schema_bundle_path,
        "Data/structures/nuverse_schema_bundle.json"
    );
    let schema = RegionSchema::open(ServerRegion::Kr, &default)
        .unwrap()
        .unwrap();
    assert!(!schema.is_versioned());
    assert_eq!(schema.game_version().as_deref(), Some("6.0.0"));
    assert_eq!(
        capture.gauge(
            names::NUVERSE_SCHEMA_BUNDLE,
            &[("region", "kr"), ("game_version", "6.0.0")]
        ),
        Some(1.0)
    );
    // 6.4 data restored with it is reported stale.
    schema.store_for(Some("6.4.0.9")).await;
    assert_eq!(
        capture.gauge(names::NUVERSE_SCHEMA_STALE, &[("region", "kr")]),
        Some(1.0)
    );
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
    // No data version yet: the newest, whatever the app version says (TW
    // numbers its app 4.2.x, the sets follow CN's data versions).
    assert_eq!(field(r#"{"dataVersion": "", "appVersion": "6.0.2"}"#), "b");
    assert_eq!(field(r#"{"dataVersion": "", "appVersion": "4.2.0"}"#), "b");
    assert_eq!(field(r#"{"dataVersion": "x", "appVersion": "6.0.2"}"#), "b");
    // Neither, or no readable file: the newest.
    assert_eq!(field(r#"{"appHash": "x"}"#), "b");
    assert_eq!(field("not json"), "b");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn tw_without_a_data_version_starts_on_the_newest_committed_set() {
    let dir = temp_dir();
    let version_path = dir.join("version.json");
    std::fs::write(
        &version_path,
        r#"{"appVersion": "4.2.0", "appHash": "h", "dataVersion": ""}"#,
    )
    .unwrap();
    let tw = config(&format!(
        "nuverse_schema_bundles_dir: {:?}\nversion_path: {version_path:?}",
        repo("Data/structures")
    ));
    let schema = RegionSchema::open(ServerRegion::Tw, &tw).unwrap().unwrap();
    assert_eq!(schema.game_version().as_deref(), Some("6.4.0"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_set_that_cannot_be_loaded_is_passed_over_for_the_next() {
    let capture = testing::capture();
    let dir = temp_dir();
    write_schema_set(&dir, "6.0.0", "6.0.0", "cn", "a");
    write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    let broken = write_schema_set(&dir, "6.5.0", "6.5.0", "cn", "c");
    std::fs::write(&broken, "{").unwrap();
    // The 6.5 set is broken: 6.5 data starts on 6.4 (stale) instead of the
    // region not starting, and the choice is retried later.
    let schema = RegionSchema::open_dir(ServerRegion::Cn, dir.clone(), Some("6.5.0.1")).unwrap();
    assert_eq!(restored_field(&schema.store()), "b");
    assert_eq!(
        capture.counter(
            names::NUVERSE_SCHEMA_RELOADS,
            &[("region", "cn"), ("result", "failed")]
        ),
        1
    );
    assert!(schema
        .retry
        .lock()
        .is_some_and(|(key, _)| key == Some((6, 5))));
    // Unknown version: the newest that loads.
    let schema = RegionSchema::open_dir(ServerRegion::Cn, dir.clone(), None).unwrap();
    assert_eq!(restored_field(&schema.store()), "b");
    std::fs::remove_dir_all(dir).unwrap();

    // Nothing loads: the region cannot start.
    let dir = temp_dir();
    for set in ["6.0.0", "6.4.0"] {
        std::fs::write(write_schema_set(&dir, set, set, "cn", "a"), "{").unwrap();
    }
    let error = RegionSchema::open_dir(ServerRegion::Cn, dir.clone(), Some("6.5.0.1"))
        .err()
        .unwrap();
    assert!(error.to_string().contains("could be loaded"), "{error}");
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
    // broken one is not loaded, the best loadable one is (here the loaded
    // 6.4) and the choice is not retried within the minute.
    let broken = write_schema_set(&dir, "6.6.0", "6.6.0", "cn", "c");
    std::fs::write(&broken, "{").unwrap();
    for _ in 0..3 {
        assert_eq!(
            restored_field(&schema.store_for(Some("6.6.0.1")).await),
            "b"
        );
    }
    assert_eq!(reloads("failed"), 1);
    // Repaired, and the minute is over: the 6.6 set.
    write_schema_set(&dir, "6.6.0", "6.6.0", "cn", "c");
    *schema.retry.lock() = Some((Some((6, 6)), Instant::now()));
    assert_eq!(
        restored_field(&schema.store_for(Some("6.6.0.1")).await),
        "c"
    );
    assert!(schema.retry.lock().is_none());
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
async fn a_switch_drops_only_the_bundle_that_schema_replaced() {
    let capture = testing::capture();
    let bundle = |version: &str| {
        capture.gauge(
            names::NUVERSE_SCHEMA_BUNDLE,
            &[("region", "cn"), ("game_version", version)],
        )
    };
    let dir = temp_dir();
    write_schema_set(&dir, "6.0.0", "6.0.0", "cn", "a");
    write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    let api = RegionSchema::open_dir(ServerRegion::Cn, dir.clone(), Some("6.0.0.48")).unwrap();
    // Another schema of the region (the master producer's, or one in a
    // concurrent test) opening on 6.4 leaves the first one's 6.0 reported.
    let producer = RegionSchema::open_dir(ServerRegion::Cn, dir.clone(), Some("6.4.0.1")).unwrap();
    assert_eq!(producer.game_version().as_deref(), Some("6.4.0"));
    assert_eq!(bundle("6.0.0"), Some(1.0));
    assert_eq!(bundle("6.4.0"), Some(1.0));
    // The first schema moving to 6.4 drops the 6.0 it replaced, although 6.4
    // was already published.
    assert_eq!(restored_field(&api.store_for(Some("6.4.0.1")).await), "b");
    assert_eq!(bundle("6.0.0"), Some(0.0));
    assert_eq!(bundle("6.4.0"), Some(1.0));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn requests_wait_for_a_reselection_in_flight() {
    let dir = temp_dir();
    write_schema_set(&dir, "6.0.0", "6.0.0", "cn", "a");
    write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    let schema = RegionSchema::open_dir(ServerRegion::Cn, dir.clone(), Some("6.0.0.48")).unwrap();
    // Another caller is reselecting: a 6.4 response waits for it instead of
    // being restored with the loaded 6.0 bundle.
    let in_flight = schema.reselect.try_lock().unwrap();
    let waiting = tokio::spawn({
        let schema = schema.clone();
        async move { restored_field(&schema.store_for(Some("6.4.0.1")).await) }
    });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(!waiting.is_finished(), "store_for did not wait");
    drop(in_flight);
    assert_eq!(waiting.await.unwrap(), "b");
    // A caller of the version the selection is for never waits.
    let in_flight = schema.reselect.try_lock().unwrap();
    assert_eq!(
        restored_field(&schema.store_for(Some("6.4.0.2")).await),
        "b"
    );
    drop(in_flight);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_response_restores_with_the_set_of_the_version_it_was_sent_with() {
    let capture = testing::capture();
    let reloads = || {
        ["kept", "switched", "failed"]
            .into_iter()
            .map(|result| {
                capture.counter(
                    names::NUVERSE_SCHEMA_RELOADS,
                    &[("region", "cn"), ("result", result)],
                )
            })
            .sum::<u64>()
    };
    let stale = || capture.gauge(names::NUVERSE_SCHEMA_STALE, &[("region", "cn")]);
    let dir = temp_dir();
    write_schema_set(&dir, "6.0.0", "6.0.0", "cn", "a");
    write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    let schema = RegionSchema::open_dir(ServerRegion::Cn, dir.clone(), Some("6.0.0.48")).unwrap();
    let live = parking_lot::Mutex::new(Some("6.4.0.1".to_string()));
    let now = || live.lock().clone();
    // A login moved the region to 6.4 while a 6.0 request was in flight.
    // The 6.4 answer switches the region; the 6.0 one is still restored
    // with the 6.0 set (the bundle the switch replaced, without a scan:
    // its directory is gone).
    assert_eq!(
        restored_field(&schema.store_for_response(Some("6.4.0.1"), &now).await),
        "b"
    );
    assert_eq!(reloads(), 1);
    std::fs::remove_dir_all(dir.join("6.0.0")).unwrap();
    for _ in 0..2 {
        assert_eq!(
            restored_field(&schema.store_for_response(Some("6.0.0.48"), &now).await),
            "a"
        );
    }
    // The region's selection and verdict stay with what it sends now.
    assert_eq!(restored_field(&schema.store()), "b");
    assert_eq!(reloads(), 1);
    assert_eq!(stale(), Some(0.0));

    // The region moves on to 6.6, whose set is broken: it is kept on 6.4
    // for 6.6 (stale, retried later) and its 6.6 answers restore with that.
    // A 6.5 answer still in flight gets the set loaded for its version.
    std::fs::write(write_schema_set(&dir, "6.6.0", "6.6.0", "cn", "d"), "{").unwrap();
    *live.lock() = Some("6.6.0.1".to_string());
    assert_eq!(
        restored_field(&schema.store_for_response(Some("6.6.0.1"), &now).await),
        "b"
    );
    assert!(schema
        .retry
        .lock()
        .is_some_and(|(key, _)| key == Some((6, 6))));
    assert_eq!(stale(), Some(1.0));
    write_schema_set(&dir, "6.5.0", "6.5.0", "cn", "c");
    assert_eq!(
        restored_field(&schema.store_for_response(Some("6.5.0.3"), &now).await),
        "c"
    );
    assert_eq!(restored_field(&schema.store()), "b");
    // No set loads at all for an answer's version: the region's bundle.
    std::fs::remove_dir_all(dir.join("6.4.0")).unwrap();
    std::fs::remove_dir_all(dir.join("6.5.0")).unwrap();
    assert_eq!(
        restored_field(&schema.store_for_response(Some("6.9.0.1"), &now).await),
        "b"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_master_decode_retries_a_second_best_choice_when_it_is_due() {
    let dir = temp_dir();
    write_schema_set(&dir, "6.0.0", "6.0.0", "cn", "a");
    let broken = write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    std::fs::write(&broken, "{").unwrap();
    // 6.4 data, the 6.4 set broken: the region starts on 6.0 for 6.4.
    let schema = RegionSchema::open_dir(ServerRegion::Cn, dir.clone(), Some("6.4.0.1")).unwrap();
    assert_eq!(restored_field(&schema.store()), "a");
    assert_eq!(
        restored_field(&schema.store_for_master(Some("6.4.0.2")).await),
        "a"
    );
    // Repaired: the 6.0 choice is reused until its retry is due, then the
    // master decodes with the repaired set (the region's selection is the
    // API path's to retry).
    write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    assert_eq!(
        restored_field(&schema.store_for_master(Some("6.4.0.2")).await),
        "a"
    );
    *schema.retry.lock() = Some((Some((6, 4)), Instant::now()));
    for _ in 0..2 {
        assert_eq!(
            restored_field(&schema.store_for_master(Some("6.4.0.2")).await),
            "b"
        );
    }
    assert_eq!(restored_field(&schema.store()), "a");
    // The API path's retry switches the region; it shares the loaded set.
    let master = schema.store_for_master(Some("6.4.0.2")).await;
    assert!(Arc::ptr_eq(
        &schema.store_for(Some("6.4.0.2")).await,
        &master
    ));
    assert!(schema.retry.lock().is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_fallback_chosen_without_a_data_version_is_retried() {
    let dir = temp_dir();
    write_schema_set(&dir, "6.0.0", "6.0.0", "cn", "a");
    let broken = write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    std::fs::write(&broken, "{").unwrap();
    let schema = RegionSchema::open_dir(ServerRegion::Cn, dir.clone(), None).unwrap();
    assert_eq!(restored_field(&schema.store()), "a");
    assert!(schema.retry.lock().is_some_and(|(key, _)| key.is_none()));
    // Still no data version: kept until the retry is due, then rescanned.
    write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    assert_eq!(restored_field(&schema.store_for(None).await), "a");
    *schema.retry.lock() = Some((None, Instant::now()));
    assert_eq!(restored_field(&schema.store_for(None).await), "b");
    assert!(schema.retry.lock().is_none());
    // Every set gone when the data moves: the loaded bundle stays, and the
    // version waits for its retry.
    std::fs::remove_dir_all(dir.join("6.0.0")).unwrap();
    std::fs::remove_dir_all(dir.join("6.4.0")).unwrap();
    assert_eq!(
        restored_field(&schema.store_for(Some("7.0.0.1")).await),
        "b"
    );
    assert!(schema
        .retry
        .lock()
        .is_some_and(|(key, _)| key == Some((7, 0))));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn the_staleness_verdict_is_made_from_the_current_selection() {
    let capture = testing::capture();
    let stale = || capture.gauge(names::NUVERSE_SCHEMA_STALE, &[("region", "cn")]);
    let dir = temp_dir();
    write_schema_set(&dir, "6.0.0", "6.0.0", "cn", "a");
    write_schema_set(&dir, "6.4.0", "6.4.0", "cn", "b");
    let schema = RegionSchema::open_dir(ServerRegion::Cn, dir.clone(), Some("6.0.0.48")).unwrap();
    assert_eq!(stale(), Some(0.0));
    // A reselection swaps the selection after another caller read the old
    // one: a verdict takes the selection and the live version when it is
    // made, never a copy taken before.
    let next = choose(&dir, ServerRegion::Cn, Some((6, 4))).result.unwrap();
    *schema.selected.write() = next;
    schema.observe(&|| Some("6.5.0.1".to_string()));
    assert_eq!(stale(), Some(1.0));
    schema.observe(&|| Some("6.4.0.1".to_string()));
    assert_eq!(stale(), Some(0.0));
    // A 6.0 answer restores with the 6.0 set, but the verdict is about the
    // region's selection (6.4) against what it sends (6.5).
    let live = || Some("6.5.0.1".to_string());
    assert_eq!(
        restored_field(&schema.store_for_response(Some("6.0.0.48"), &live).await),
        "a"
    );
    assert_eq!(stale(), Some(1.0));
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
    assert_eq!(ctx.identity_data_version().as_deref(), Some("6.0.0.48"));
    assert_eq!(
        restored_field(
            &ctx.schema_for_api(ctx.identity_data_version().as_deref())
                .await
                .unwrap()
        ),
        "a"
    );

    // A master of 6.4 data being produced decodes with the 6.4 set, but the
    // region's choice and verdict stay with the version it sends (no
    // back-and-forth between the producer and API responses).
    let capture = testing::capture();
    let reloads = || {
        ["kept", "switched", "failed"]
            .into_iter()
            .map(|result| {
                capture.counter(
                    names::NUVERSE_SCHEMA_RELOADS,
                    &[("region", "cn"), ("result", result)],
                )
            })
            .sum::<u64>()
    };
    for _ in 0..2 {
        assert_eq!(
            restored_field(&ctx.schema_for_master("6.4.0.2").await.unwrap()),
            "b"
        );
        assert_eq!(
            restored_field(
                &ctx.schema_for_api(ctx.identity_data_version().as_deref())
                    .await
                    .unwrap()
            ),
            "a"
        );
    }
    assert_eq!(restored_field(&ctx.schema().unwrap()), "a");
    assert_eq!(reloads(), 0);
    // Empty: the loaded bundle.
    assert_eq!(
        restored_field(&ctx.schema_for_master("").await.unwrap()),
        "a"
    );

    // A login reports 6.4 data: API answers restore with the 6.4 set.
    state
        .apply(VersionEvent::LoginSupplied(DataVersions {
            data_version: "6.4.0.2".to_string(),
            asset_version: String::new(),
        }))
        .await
        .unwrap();
    assert_eq!(
        restored_field(
            &ctx.schema_for_api(ctx.identity_data_version().as_deref())
                .await
                .unwrap()
        ),
        "b"
    );
    assert_eq!(restored_field(&ctx.schema().unwrap()), "b");
    assert_eq!(reloads(), 1);
    // An answer to a request sent before the login is in 6.0 data.
    assert_eq!(
        restored_field(&ctx.schema_for_api(Some("6.0.0.48")).await.unwrap()),
        "a"
    );
    // A request sent without a data version: the region's bundle.
    assert_eq!(
        restored_field(&ctx.schema_for_api(Some("")).await.unwrap()),
        "b"
    );
    assert_eq!(reloads(), 1);
    // A master of the version now selected: the loaded bundle; another
    // version: its set, the region staying on 6.4.
    assert!(Arc::ptr_eq(
        &ctx.schema_for_master("6.4.0.3").await.unwrap(),
        &ctx.schema().unwrap()
    ));
    assert_eq!(
        restored_field(&ctx.schema_for_master("6.0.0.50").await.unwrap()),
        "a"
    );
    assert_eq!(restored_field(&ctx.schema().unwrap()), "b");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn the_app_version_never_chooses_or_judges_a_bundle() {
    let capture = testing::capture();
    let dir = temp_dir();
    let version_path = dir.join("version.json");
    std::fs::write(
        &version_path,
        r#"{"appVersion":"4.2.0","appHash":"h","dataVersion":"","assetVersion":""}"#,
    )
    .unwrap();
    let config = config(&format!(
        "nuverse_schema_bundles_dir: {:?}\nversion_path: {version_path:?}\n\
         aes_key_hex: 00112233445566778899aabbccddeeff\naes_iv_hex: ffeeddccbbaa99887766554433221100",
        repo("Data/structures")
    ));
    let state = Arc::new(VersionState::for_server(ServerRegion::Tw, &config));
    state.load().await.unwrap();
    let schema = RegionSchema::open(ServerRegion::Tw, &config).unwrap();
    let ctx = RegionContext::new(
        ServerRegion::Tw,
        config,
        reqwest::Client::new(),
        schema,
        state.clone(),
    )
    .unwrap();
    // X-App-Version 4.2.0 is sent, no data version: the newest set, kept.
    assert_eq!(ctx.identity_data_version(), None);
    let loaded = ctx.schema().unwrap();
    assert!(Arc::ptr_eq(
        &ctx.schema_for_api(ctx.identity_data_version().as_deref())
            .await
            .unwrap(),
        &loaded
    ));
    assert_eq!(
        ctx.region_schema().unwrap().game_version().as_deref(),
        Some("6.4.0")
    );
    assert_eq!(
        capture.gauge(names::NUVERSE_SCHEMA_STALE, &[("region", "tw")]),
        None
    );
    std::fs::remove_dir_all(dir).unwrap();
}
