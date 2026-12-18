//! Ingest role tests. The PostgreSQL ones are `#[ignore]`d: set
//! `HARUKI_TEST_INGEST_DSN` to a scratch database whose user may create
//! databases (each test creates and drops its own), then
//! `cargo test ingest:: -- --ignored`. `HARUKI_TEST_INGEST_MASTER_DIR`
//! additionally runs the equivalence check over a full master directory.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use sea_orm::{
    ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement, TransactionTrait,
};
use sha2::Digest as _;

use super::run::TargetOutcome;
use super::target::{typed_table_ddl, TableShape};
use super::{Ingester, Target};
use crate::config::{IngestConfig, IngestTargetConfig, ServerRegion, TableSelection};
use crate::ingest_engine::{IngestionEngine, MasterSchema};
use sekai_core::manifest::{manifest_content_hash, MasterManifest, MasterManifestFile};

const FIXTURE: &str = "src/testdata/ingest_fixture";
const JP: ServerRegion = ServerRegion::Jp;

// ---------------------------------------------------------------- registry mock

#[derive(Default)]
struct MockState {
    blob_store: String,
    current: HashMap<String, MasterManifest>,
    blobs: HashMap<String, Vec<u8>>,
    hits: HashMap<String, usize>,
    /// Digests answered 404 (a pruned manifest's blobs).
    gone: HashSet<String>,
    /// Becomes `current` of jp when a gone digest is requested.
    on_gone: Option<MasterManifest>,
}

type Mock = Arc<parking_lot::Mutex<MockState>>;

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{address}")
}

async fn mock_registry(blob_store: &str) -> (String, Mock) {
    let mock: Mock = Arc::new(parking_lot::Mutex::new(MockState {
        blob_store: blob_store.to_string(),
        ..Default::default()
    }));
    let router = Router::new()
        .route(
            "/health",
            get(|State(m): State<Mock>| async move {
                axum::Json(serde_json::json!({"blobStore": m.lock().blob_store}))
            }),
        )
        .route(
            "/v1/master/{region}/current",
            get(
                |State(m): State<Mock>, Path(region): Path<String>| async move {
                    match m.lock().current.get(&region) {
                        Some(c) => axum::Json(c.clone()).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .route(
            "/v1/master/{region}/blob/{sha}",
            get(
                |State(m): State<Mock>, Path((_r, sha)): Path<(String, String)>| async move {
                    let mut m = m.lock();
                    if m.gone.contains(&sha) {
                        if let Some(next) = m.on_gone.take() {
                            m.current.insert("jp".into(), next);
                        }
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    *m.hits.entry(sha.clone()).or_default() += 1;
                    match m.blobs.get(&sha) {
                        Some(b) => Response::new(axum::body::Body::from(b.clone())),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .with_state(mock.clone());
    (serve(router).await, mock)
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

/// A manifest for `files` (not yet current).
fn manifest(mock: &Mock, files: &BTreeMap<String, Vec<u8>>, data_version: &str) -> MasterManifest {
    let mut entries = Vec::new();
    let mut m = mock.lock();
    for (name, bytes) in files {
        let digest = sha(bytes);
        m.blobs.insert(digest.clone(), bytes.clone());
        entries.push(MasterManifestFile {
            name: name.clone(),
            size: bytes.len() as u64,
            sha256: digest,
        });
    }
    MasterManifest {
        server: "jp".into(),
        app_version: "6.0.0".into(),
        app_hash: "h".into(),
        data_version: data_version.into(),
        asset_version: data_version.into(),
        asset_hash: "a".into(),
        cdn_version: 0,
        generated_at: "2026-09-25T00:00:00Z".into(),
        content_hash: manifest_content_hash(&entries),
        git_commit: Some("0123abcd".into()),
        files: entries,
    }
}

fn publish(mock: &Mock, files: &BTreeMap<String, Vec<u8>>, data_version: &str) -> MasterManifest {
    let m = manifest(mock, files, data_version);
    mock.lock().current.insert("jp".into(), m.clone());
    m
}

fn hits(mock: &Mock, bytes: &[u8]) -> usize {
    mock.lock().hits.get(&sha(bytes)).copied().unwrap_or(0)
}

fn fixture() -> BTreeMap<String, Vec<u8>> {
    fixture_from(FIXTURE)
}

fn fixture_from(dir: &str) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            files.insert(
                path.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(&path).unwrap(),
            );
        }
    }
    files
}

/// Replace one file's rows.
fn with_rows(
    files: &BTreeMap<String, Vec<u8>>,
    name: &str,
    edit: impl FnOnce(&mut Vec<serde_json::Value>),
) -> BTreeMap<String, Vec<u8>> {
    let mut files = files.clone();
    let mut rows: Vec<serde_json::Value> = serde_json::from_slice(&files[name]).unwrap();
    edit(&mut rows);
    files.insert(name.to_string(), serde_json::to_vec(&rows).unwrap());
    files
}

// ---------------------------------------------------------------- config

fn target_cfg(name: &str, dsn: &str) -> IngestTargetConfig {
    let mut cfg: IngestTargetConfig =
        serde_yaml::from_str(&format!("name: {name}\ndsn: \"{dsn}\"\n")).unwrap();
    cfg.regions = vec![JP];
    cfg.required_tables = TableSelection::List(vec!["cards".into()]);
    cfg
}

fn ingest_cfg(registry_url: &str, stage_tables: usize) -> IngestConfig {
    let mut cfg: IngestConfig =
        serde_yaml::from_str(&format!("registry_url: \"{registry_url}\"\n")).unwrap();
    cfg.webhook_token = "hook-token".into();
    cfg.stage_tables = stage_tables;
    cfg
}

async fn ingester(
    registry_url: &str,
    stage_tables: usize,
    targets: Vec<IngestTargetConfig>,
) -> Arc<Ingester> {
    let mut cfg = ingest_cfg(registry_url, stage_tables);
    cfg.targets = targets.clone();
    let mut opened = Vec::new();
    for t in targets {
        opened.push(Arc::new(Target::open(t, 5).await.unwrap()));
    }
    Arc::new(Ingester::with_targets(cfg, opened))
}

fn outcome<'a>(outcomes: &'a [(String, TargetOutcome)], target: &str) -> &'a TargetOutcome {
    &outcomes.iter().find(|(n, _)| n == target).unwrap().1
}

fn written(o: &TargetOutcome) -> (usize, usize, bool) {
    match o {
        TargetOutcome::Ingested {
            written,
            removed,
            staged,
            ..
        } => (*written, *removed, *staged),
        other => panic!("expected Ingested, got {other:?}"),
    }
}

// ---------------------------------------------------------------- databases

struct Dbs {
    admin: DatabaseConnection,
    base: String,
    names: Vec<String>,
}

impl Dbs {
    async fn new() -> Self {
        let base = std::env::var("HARUKI_TEST_INGEST_DSN")
            .unwrap_or_else(|_| "postgres://haruki:sekai@localhost:5432/ingest_test".to_string());
        let admin = Database::connect(&base).await.unwrap();
        Self {
            admin,
            base,
            names: Vec::new(),
        }
    }

    /// A fresh, empty database.
    async fn create_empty(&mut self, prefix: &str) -> (String, DatabaseConnection) {
        let name = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
        self.admin
            .execute_unprepared(&format!("CREATE DATABASE {name}"))
            .await
            .unwrap();
        self.names.push(name.clone());
        let (head, _) = self.base.rsplit_once('/').unwrap();
        let dsn = format!("{head}/{name}");
        let db = Database::connect(&dsn).await.unwrap();
        (dsn, db)
    }

    /// A fresh database with every typed table of the schema.
    async fn create(&mut self, prefix: &str) -> (String, DatabaseConnection) {
        let (dsn, db) = self.create_empty(prefix).await;
        let schema = MasterSchema::load("schema_info.json").await.unwrap();
        let mut ddl = String::new();
        for table in schema.table_names() {
            ddl.push_str(&typed_table_ddl(&schema, table).unwrap());
        }
        db.execute_unprepared(&ddl).await.unwrap();
        (dsn, db)
    }

    async fn drop_all(self) {
        for name in self.names {
            let _ = self
                .admin
                .execute_unprepared(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
                .await;
        }
    }
}

async fn scalar_i64(db: &DatabaseConnection, sql: &str) -> i64 {
    let row = db
        .query_one_raw(Statement::from_string(DbBackend::Postgres, sql))
        .await
        .unwrap()
        .unwrap();
    row.try_get_by_index::<i64>(0).unwrap()
}

/// Row count and digest of a table's rows for jp (serial `id` excluded).
async fn digest(db: &DatabaseConnection, table: &str) -> (i64, String) {
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            format!(
                "SELECT count(*) AS n, coalesce(md5(string_agg(r, E'\\n' ORDER BY r)), '') AS h \
                 FROM (SELECT (to_jsonb(t) - 'id')::text AS r FROM \"{table}\" t \
                       WHERE server_region = 'jp') x"
            ),
        ))
        .await
        .unwrap()
        .unwrap();
    (row.try_get("", "n").unwrap(), row.try_get("", "h").unwrap())
}

/// Tables the files map to (for this schema).
fn mapped_tables(files: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, String> {
    let schema =
        MasterSchema::parse(&std::fs::read_to_string("schema_info.json").unwrap()).unwrap();
    files
        .keys()
        .filter_map(|f| {
            let stem = f.strip_suffix(".json").unwrap();
            schema
                .resolve_table_name(stem)
                .filter(|t| !crate::ingest_engine::is_legacy_skipped_table(t))
                .map(|t| (f.clone(), t))
        })
        .collect()
}

async fn old_path_ingest(db: &DatabaseConnection, files: &BTreeMap<String, Vec<u8>>) {
    let dir = std::env::temp_dir().join(format!("haruki_ingest_old_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in files {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    IngestionEngine::new(db.clone())
        .await
        .unwrap()
        .ingest_master_data(dir.to_str().unwrap(), "jp")
        .await
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

async fn assert_same_as_old(
    old: &DatabaseConnection,
    new: &DatabaseConnection,
    tables: impl IntoIterator<Item = &String>,
) {
    for table in tables {
        let expected = digest(old, table).await;
        assert!(expected.0 > 0, "{table}: the old path wrote no rows");
        assert_eq!(digest(new, table).await, expected, "{table}");
    }
}

// ---------------------------------------------------------------- PostgreSQL tests

/// The new role, ingesting a real-data fixture into two targets (one staged
/// full target with raw rows, one allow-list target in one transaction),
/// produces exactly the rows of the old in-sync path; every file is fetched
/// once however many targets need it; an update rewrites only its file.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn two_targets_match_the_old_path_and_fetch_each_file_once() {
    let mut dbs = Dbs::new().await;
    let (_, old) = dbs.create("ing_old").await;
    let (dsn_a, db_a) = dbs.create("ing_a").await;
    let (dsn_b, db_b) = dbs.create("ing_b").await;
    let (url, mock) = mock_registry("pg").await;
    let files = fixture();
    let mapped = mapped_tables(&files);
    assert!(mapped.len() >= 12, "{mapped:?}");
    let v1 = publish(&mock, &files, "1.0.0.1");

    let mut a = target_cfg("full", &dsn_a);
    a.raw = true;
    let mut b = target_cfg("subset", &dsn_b);
    let subset = [
        "cards",
        "events",
        "musics",
        "ngWords",
        "cardRarities",
        "resourceBoxes",
    ];
    b.tables = TableSelection::List(subset.iter().map(|s| s.to_string()).collect());
    // `full` rewrites more than 8 tables (staged), `subset` fewer (one txn).
    let ing = ingester(&url, 8, vec![a, b]).await;

    let outcomes = ing.reconcile_region(JP).await;
    assert_eq!(written(outcome(&outcomes, "full")), (mapped.len(), 0, true));
    assert_eq!(
        written(outcome(&outcomes, "subset")),
        (subset.len(), 0, false)
    );
    for (file, bytes) in &files {
        let expected = usize::from(mapped.contains_key(file));
        assert_eq!(hits(&mock, bytes), expected, "{file} fetched");
    }

    old_path_ingest(&old, &files).await;
    assert_same_as_old(&old, &db_a, mapped.values()).await;
    let subset_tables: Vec<String> = mapped
        .values()
        .filter(|t| {
            [
                "cards",
                "events",
                "musics",
                "ngwords",
                "cardrarities",
                "resourceboxes",
            ]
            .contains(&t.as_str())
        })
        .cloned()
        .collect();
    assert_eq!(subset_tables.len(), subset.len());
    assert_same_as_old(&old, &db_b, subset_tables.iter()).await;
    assert_eq!(digest(&db_b, "skills").await.0, 0, "not selected");

    // Raw rows: one per typed row for `full`, none for `subset`.
    let mut typed_rows = 0;
    for table in mapped.values() {
        typed_rows += digest(&db_a, table).await.0;
    }
    assert_eq!(
        scalar_i64(&db_a, "SELECT count(*) FROM master_raw").await,
        typed_rows
    );
    assert_eq!(
        scalar_i64(&db_b, "SELECT count(*) FROM master_raw").await,
        0
    );
    for db in [&db_a, &db_b] {
        let row = db
            .query_one_raw(Statement::from_string(
                DbBackend::Postgres,
                "SELECT content_hash, data_version, status FROM master_ingest_version",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.try_get::<String>("", "content_hash").unwrap(),
            v1.content_hash
        );
        assert_eq!(row.try_get::<String>("", "status").unwrap(), "ok");
    }
    // State rows cover every manifest file, per target.
    assert_eq!(
        scalar_i64(
            &db_a,
            "SELECT count(*) FROM master_ingest_state WHERE target = 'full'"
        )
        .await,
        files.len() as i64
    );

    // Skip unchanged: nothing is fetched or written again.
    let again = ing.reconcile_region(JP).await;
    for name in ["full", "subset"] {
        assert!(
            matches!(outcome(&again, name), TargetOutcome::UpToDate { .. }),
            "{again:?}"
        );
    }
    assert_eq!(hits(&mock, &files["cards.json"]), 1);

    // An update of one file: only it is fetched and written, in one
    // transaction; rows removed from the file leave the table.
    let v2_files = with_rows(&files, "cards.json", |rows| {
        rows.pop();
        rows[0]["prefix"] = serde_json::json!("changed prefix");
        rows[1]["brandNewField"] = serde_json::json!(1);
    });
    publish(&mock, &v2_files, "1.0.0.2");
    let outcomes = ing.reconcile_region(JP).await;
    assert_eq!(written(outcome(&outcomes, "full")), (1, 0, false));
    assert_eq!(written(outcome(&outcomes, "subset")), (1, 0, false));
    assert_eq!(hits(&mock, &v2_files["cards.json"]), 1);
    assert_eq!(hits(&mock, &files["events.json"]), 1);
    old_path_ingest(&old, &v2_files).await;
    assert_same_as_old(&old, &db_a, mapped.values()).await;
    assert_same_as_old(&old, &db_b, subset_tables.iter()).await;
    // The unknown key is reported, and kept in the raw row.
    let unknown = scalar_i64(
        &db_a,
        "SELECT count(*) FROM master_ingest_version WHERE unknown_keys->'cards' ? 'brandNewField'",
    )
    .await;
    assert_eq!(unknown, 1);
    assert_eq!(
        scalar_i64(
            &db_a,
            "SELECT count(*) FROM master_raw WHERE table_name = 'cards' AND raw ? 'brandNewField'"
        )
        .await,
        1
    );
    assert_eq!(
        scalar_i64(
            &db_a,
            "SELECT count(*) FROM master_raw WHERE table_name = 'cards'"
        )
        .await,
        9
    );
    dbs.drop_all().await;
}

/// Full master directory (e.g. a region's git worktree):
/// `HARUKI_TEST_INGEST_MASTER_DIR=/path/to/master cargo test full_master -- --ignored`.
#[tokio::test]
#[ignore] // Requires PostgreSQL and a master directory
async fn full_master_directory_matches_the_old_path() {
    let Ok(dir) = std::env::var("HARUKI_TEST_INGEST_MASTER_DIR") else {
        eprintln!("HARUKI_TEST_INGEST_MASTER_DIR not set; skipped");
        return;
    };
    let mut dbs = Dbs::new().await;
    let (_, old) = dbs.create("ing_old").await;
    let (dsn_a, db_a) = dbs.create("ing_a").await;
    let (url, mock) = mock_registry("pg").await;
    let files = fixture_from(&dir);
    publish(&mock, &files, "1.0.0.1");
    // Typed rows only: raw rows would roughly double the scratch database.
    let mut a = target_cfg("full", &dsn_a);
    a.required_tables = TableSelection::Keyword("default".into());
    let ing = ingester(&url, 25, vec![a]).await;
    let started = std::time::Instant::now();
    let outcomes = ing.reconcile_region(JP).await;
    eprintln!("new path: {:?} in {:?}", outcomes, started.elapsed());
    let mapped = mapped_tables(&files);
    assert_eq!(written(outcome(&outcomes, "full")).0, mapped.len());
    let started = std::time::Instant::now();
    old_path_ingest(&old, &files).await;
    eprintln!("old path: {:?}", started.elapsed());
    for table in mapped.values() {
        assert_eq!(
            digest(&db_a, table).await,
            digest(&old, table).await,
            "{table}"
        );
    }
    let outcomes = ing.reconcile_region(JP).await;
    assert!(matches!(
        outcome(&outcomes, "full"),
        TargetOutcome::UpToDate { .. }
    ));
    dbs.drop_all().await;
}

/// A mapping change (raw turned on, a column dropped) re-ingests exactly the
/// affected tables although no master file changed.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn mapping_change_reingests_only_affected_tables() {
    let mut dbs = Dbs::new().await;
    let (dsn, db) = dbs.create("ing_map").await;
    let (url, mock) = mock_registry("pg").await;
    let files = fixture();
    let mapped = mapped_tables(&files);
    publish(&mock, &files, "1.0.0.1");
    let cfg = target_cfg("main", &dsn);
    let outcomes = ingester(&url, 100, vec![cfg.clone()])
        .await
        .reconcile_region(JP)
        .await;
    assert_eq!(written(outcome(&outcomes, "main")).0, mapped.len());
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM master_raw").await, 0);

    // raw: true changes every table's mapping hash.
    let mut raw_cfg = cfg.clone();
    raw_cfg.raw = true;
    let ing = ingester(&url, 100, vec![raw_cfg]).await;
    let outcomes = ing.reconcile_region(JP).await;
    assert_eq!(written(outcome(&outcomes, "main")).0, mapped.len());
    assert!(scalar_i64(&db, "SELECT count(*) FROM master_raw").await > 0);
    assert_eq!(hits(&mock, &files["musics.json"]), 2);

    // A column dropped from one table: only that table is rewritten.
    db.execute_unprepared("ALTER TABLE musics DROP COLUMN lyricist")
        .await
        .unwrap();
    let outcomes = ing.reconcile_region(JP).await;
    assert_eq!(written(outcome(&outcomes, "main")), (1, 0, false));
    assert_eq!(hits(&mock, &files["musics.json"]), 3);
    assert_eq!(hits(&mock, &files["cards.json"]), 2);
    let outcomes = ing.reconcile_region(JP).await;
    assert!(matches!(
        outcome(&outcomes, "main"),
        TargetOutcome::UpToDate { .. }
    ));
    dbs.drop_all().await;
}

/// Rows (game_id, card_parameters, xmin) of the jp cards.
async fn card_parameter_rows(db: &DatabaseConnection) -> Vec<(i64, serde_json::Value, String)> {
    db.query_all_raw(Statement::from_string(
        DbBackend::Postgres,
        "SELECT game_id, card_parameters, xmin::text AS x FROM cards \
         WHERE server_region = 'jp' ORDER BY game_id",
    ))
    .await
    .unwrap()
    .into_iter()
    .map(|r| {
        (
            r.try_get("", "game_id").unwrap(),
            r.try_get("", "card_parameters").unwrap(),
            r.try_get("", "x").unwrap(),
        )
    })
    .collect()
}

/// The `cards.card_parameters` compaction, deployed over a database the
/// previous release filled: only cards.json is rewritten, CP rows become
/// the Nuverse shape (equal to an object-shaped file of the same cards),
/// object-shaped rows are not touched, `master_raw` keeps the file's rows
/// and the recorded contentHash stays.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn card_parameters_compaction_rewrites_only_cards() {
    let mut dbs = Dbs::new().await;
    let (dsn_cp, db_cp) = dbs.create("ing_cards_cp").await;
    let (dsn_nv, db_nv) = dbs.create("ing_cards_nv").await;
    let (url_cp, mock_cp) = mock_registry("pg").await;
    let (url_nv, mock_nv) = mock_registry("pg").await;
    let files = fixture();
    let mapped = mapped_tables(&files);
    // The same cards with object-shaped parameters, as CN/TW/KR ship them.
    let nuverse_files = with_rows(&files, "cards.json", |rows| {
        for row in rows.iter_mut() {
            let mut shaped = serde_json::Map::new();
            for p in row["cardParameters"].as_array().unwrap() {
                shaped
                    .entry(p["cardParameterType"].as_str().unwrap())
                    .or_insert_with(|| serde_json::json!([]))
                    .as_array_mut()
                    .unwrap()
                    .push(p["power"].clone());
            }
            row["cardParameters"] = serde_json::Value::Object(shaped);
        }
    });
    let v_cp = publish(&mock_cp, &files, "1.0.0.1");
    publish(&mock_nv, &nuverse_files, "1.0.0.1");
    let mut cfg_cp = target_cfg("main", &dsn_cp);
    cfg_cp.raw = true;
    let ing_cp = ingester(&url_cp, 100, vec![cfg_cp]).await;
    let ing_nv = ingester(&url_nv, 100, vec![target_cfg("main", &dsn_nv)]).await;
    for ing in [&ing_cp, &ing_nv] {
        let outcomes = ing.reconcile_region(JP).await;
        assert_eq!(written(outcome(&outcomes, "main")).0, mapped.len());
    }
    let compacted = card_parameter_rows(&db_cp).await;
    assert_eq!(compacted.len(), 10);
    assert!(compacted.iter().all(|(_, v, _)| v.is_object()));
    let strip = |rows: &[(i64, serde_json::Value, String)]| {
        rows.iter()
            .map(|(id, v, _)| (*id, v.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(strip(&compacted), strip(&card_parameter_rows(&db_nv).await));
    let raw_arrays = "SELECT count(*) FROM master_raw WHERE table_name = 'cards' \
                      AND jsonb_typeof(raw->'cardParameters') = 'array'";
    assert_eq!(scalar_i64(&db_cp, raw_arrays).await, 10);

    // What the previous release left: expanded rows, its mapping hash.
    db_cp
        .execute_unprepared(
            "UPDATE cards c SET card_parameters = r.raw->'cardParameters' FROM master_raw r \
             WHERE r.table_name = 'cards' AND (r.raw->>'id')::bigint = c.game_id",
        )
        .await
        .unwrap();
    for db in [&db_cp, &db_nv] {
        db.execute_unprepared(
            "UPDATE master_ingest_state SET mapping_hash = 'previous' WHERE file = 'cards.json'",
        )
        .await
        .unwrap();
    }
    let expanded = card_parameter_rows(&db_cp).await;
    assert!(expanded.iter().all(|(_, v, _)| v.is_array()));
    let untouched = card_parameter_rows(&db_nv).await;

    for ing in [&ing_cp, &ing_nv] {
        let outcomes = ing.reconcile_region(JP).await;
        assert_eq!(written(outcome(&outcomes, "main")), (1, 0, false));
    }
    assert_eq!(hits(&mock_cp, &files["cards.json"]), 2);
    assert_eq!(hits(&mock_cp, &files["musics.json"]), 1);
    let after = card_parameter_rows(&db_cp).await;
    assert_eq!(strip(&after), strip(&compacted));
    assert!(after
        .iter()
        .zip(&expanded)
        .all(|((_, _, x1), (_, _, x0))| x1 != x0));
    // Object-shaped rows compare equal: no row is updated.
    assert_eq!(card_parameter_rows(&db_nv).await, untouched);
    assert_eq!(scalar_i64(&db_cp, raw_arrays).await, 10);
    let row = db_cp
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT content_hash FROM master_ingest_version",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.try_get::<String>("", "content_hash").unwrap(),
        v_cp.content_hash
    );
    dbs.drop_all().await;
}

/// A file missing from one version keeps its rows; missing from the next
/// ingested version too, the rows are deleted. A file back in between
/// resets the count; a protected table is never cleared (the run fails).
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn removed_table_is_cleared_after_two_consecutive_missing_versions() {
    let mut dbs = Dbs::new().await;
    let (dsn, db) = dbs.create("ing_rm").await;
    let (url, mock) = mock_registry("pg").await;
    let files = fixture();
    publish(&mock, &files, "1.0.0.1");
    let mut cfg = target_cfg("main", &dsn);
    cfg.raw = true;
    let ing = ingester(&url, 100, vec![cfg]).await;
    ing.reconcile_region(JP).await;
    let tags = digest(&db, "musictags").await;
    assert!(tags.0 > 0);
    let missing = |db: DatabaseConnection| async move {
        scalar_i64(
            &db,
            "SELECT count(*) FROM master_ingest_state WHERE file = 'musicTags.json' \
             AND missing_since IS NOT NULL",
        )
        .await
    };

    let mut without_tags = files.clone();
    without_tags.remove("musicTags.json");
    publish(&mock, &without_tags, "1.0.0.2");
    let outcomes = ing.reconcile_region(JP).await;
    assert_eq!(written(outcome(&outcomes, "main")), (0, 0, false));
    assert_eq!(
        digest(&db, "musictags").await,
        tags,
        "first miss keeps rows"
    );
    assert_eq!(missing(db.clone()).await, 1);
    // Re-running the same version is not a second miss, and a true no-op:
    // the version row is not rewritten.
    let finished = |db: DatabaseConnection| async move {
        let row = db
            .query_one_raw(Statement::from_string(
                DbBackend::Postgres,
                "SELECT finished_at::text AS f FROM master_ingest_version",
            ))
            .await
            .unwrap()
            .unwrap();
        row.try_get::<String>("", "f").unwrap()
    };
    let before = finished(db.clone()).await;
    let outcomes = ing.reconcile_region(JP).await;
    assert!(
        matches!(outcome(&outcomes, "main"), TargetOutcome::UpToDate { .. }),
        "{outcomes:?}"
    );
    assert_eq!(finished(db.clone()).await, before);
    assert_eq!(digest(&db, "musictags").await, tags);

    // Back in between: the count restarts.
    publish(&mock, &files, "1.0.0.3");
    let outcomes = ing.reconcile_region(JP).await;
    assert_eq!(written(outcome(&outcomes, "main")), (0, 0, false));
    assert_eq!(missing(db.clone()).await, 0);
    publish(&mock, &without_tags, "1.0.0.4");
    ing.reconcile_region(JP).await;
    assert_eq!(digest(&db, "musictags").await, tags, "first miss again");

    // Second consecutive miss: rows (typed and raw) and state are gone.
    let v5 = with_rows(&without_tags, "events.json", |rows| {
        rows[0]["name"] = serde_json::json!("renamed");
    });
    publish(&mock, &v5, "1.0.0.5");
    let outcomes = ing.reconcile_region(JP).await;
    assert_eq!(written(outcome(&outcomes, "main")), (1, 1, false));
    assert_eq!(digest(&db, "musictags").await.0, 0);
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM master_raw WHERE table_name = 'musictags'"
        )
        .await,
        0
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM master_ingest_state WHERE file = 'musicTags.json'"
        )
        .await,
        0
    );

    // A protected table disappearing fails the target and keeps everything.
    let mut without_cards = v5.clone();
    without_cards.remove("cards.json");
    publish(&mock, &without_cards, "1.0.0.6");
    let cards = digest(&db, "cards").await;
    let outcomes = ing.reconcile_region(JP).await;
    match outcome(&outcomes, "main") {
        TargetOutcome::Failed { error } => assert!(error.contains("protected"), "{error}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(digest(&db, "cards").await, cards);
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT data_version, status FROM master_ingest_version",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.try_get::<String>("", "data_version").unwrap(),
        "1.0.0.5"
    );
    assert_eq!(row.try_get::<String>("", "status").unwrap(), "failed");
    dbs.drop_all().await;
}

/// `min_ratio` refuses a truncated table until allow-shrink names it for
/// that contentHash; the webhook needs the bearer token.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn min_ratio_blocks_a_shrink_until_allowed_and_webhook_auth() {
    let mut dbs = Dbs::new().await;
    let (dsn, db) = dbs.create("ing_shrink").await;
    let (url, mock) = mock_registry("pg").await;
    let files = fixture();
    publish(&mock, &files, "1.0.0.1");
    let ing = ingester(&url, 100, vec![target_cfg("main", &dsn)]).await;
    ing.reconcile_region(JP).await;
    let musics = digest(&db, "musics").await;
    assert_eq!(musics.0, 40);

    let v2_files = with_rows(&files, "musics.json", |rows| rows.truncate(5));
    let v2 = publish(&mock, &v2_files, "1.0.0.2");
    let outcomes = ing.reconcile_region(JP).await;
    match outcome(&outcomes, "main") {
        TargetOutcome::Failed { error } => assert!(error.contains("min_ratio"), "{error}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(digest(&db, "musics").await, musics, "rolled back");

    let base = serve(super::http::router(ing.clone())).await;
    let client = reqwest::Client::new();
    let body = serde_json::json!({"contentHash": v2.content_hash, "tables": ["musics"]});
    let url_shrink = format!("{base}/v1/ingest/main/jp/allow-shrink");
    let resp = client.post(&url_shrink).json(&body).send().await.unwrap();
    assert_eq!(resp.status(), 401);
    let resp = client
        .post(format!("{base}/v1/ingest/nope/jp/allow-shrink"))
        .bearer_auth("hook-token")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    let resp = client
        .post(&url_shrink)
        .bearer_auth("hook-token")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    // The POST triggered a background reconcile; run one here as well (the
    // advisory lock makes one of them skip as busy).
    let mut done = false;
    for _ in 0..100 {
        ing.reconcile_region(JP).await;
        if digest(&db, "musics").await.0 == 5 {
            done = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(done, "allow-shrink applied");
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM master_ingest_version WHERE status = 'ok' AND error LIKE '%allow-shrink%'"
        )
        .await,
        1
    );

    // Webhook: token required; a valid one triggers a reconcile.
    let hook = format!("{base}/internal/master-updated");
    let notice = serde_json::json!({"server": "jp", "dataVersion": "x"});
    let resp = client.post(&hook).json(&notice).send().await.unwrap();
    assert_eq!(resp.status(), 401);
    let resp = client
        .post(&hook)
        .bearer_auth("wrong")
        .json(&notice)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let resp = client
        .post(&hook)
        .bearer_auth("hook-token")
        .json(&notice)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client
        .post(&hook)
        .bearer_auth("hook-token")
        .json(&serde_json::json!({"server": "cn"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "no target ingests cn");
    let health: serde_json::Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(health["targets"]["main"]["jp"]["outcome"].is_string());
    dbs.drop_all().await;
}

/// A target that fails while it is the only receiver of a file does not take
/// the other targets down with it.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn a_failing_sole_receiver_does_not_fail_other_targets() {
    let mut dbs = Dbs::new().await;
    let (dsn_a, db_a) = dbs.create("ing_iso_a").await;
    let (dsn_b, db_b) = dbs.create("ing_iso_b").await;
    let (url, mock) = mock_registry("pg").await;
    let files = fixture();
    publish(&mock, &files, "1.0.0.1");
    let a = target_cfg("wide", &dsn_a);
    let mut b = target_cfg("narrow", &dsn_b);
    b.tables = TableSelection::List(vec!["cards".into(), "musics".into()]);
    let ing = ingester(&url, 100, vec![a, b]).await;
    ing.reconcile_region(JP).await;

    // honors (only `wide` reads it) grows past several row batches and no
    // longer fits `wide`'s column type: `wide` fails while staging it.
    db_a.execute_unprepared("ALTER TABLE honors ALTER COLUMN name TYPE bigint USING NULL")
        .await
        .unwrap();
    let mut v2 = with_rows(&files, "honors.json", |rows| {
        let template = rows[0].clone();
        rows.clear();
        for i in 0..(crate::ingest_engine::ROWS_PER_BATCH * 4) {
            let mut row = template.clone();
            row["id"] = serde_json::json!(i + 1);
            rows.push(row);
        }
    });
    v2 = with_rows(&v2, "musics.json", |rows| {
        rows[0]["title"] = serde_json::json!("retitled");
    });
    publish(&mock, &v2, "1.0.0.2");
    let outcomes = ing.reconcile_region(JP).await;
    assert!(
        matches!(outcome(&outcomes, "wide"), TargetOutcome::Failed { .. }),
        "{outcomes:?}"
    );
    assert_eq!(written(outcome(&outcomes, "narrow")), (1, 0, false));
    assert_eq!(
        scalar_i64(
            &db_b,
            "SELECT count(*) FROM musics WHERE title = 'retitled'"
        )
        .await,
        1
    );
    dbs.drop_all().await;
}

/// A blob that 404s mid-run (the registry pruned that manifest) abandons the
/// run without recording anything and restarts from the new `current`.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn pruned_blob_restarts_from_the_new_current() {
    let mut dbs = Dbs::new().await;
    let (dsn, db) = dbs.create("ing_gone").await;
    let (url, mock) = mock_registry("pg").await;
    let files = fixture();
    let v2_files = with_rows(&files, "events.json", |rows| rows.truncate(8));
    let v2 = manifest(&mock, &v2_files, "1.0.0.2");
    publish(&mock, &files, "1.0.0.1");
    {
        let mut m = mock.lock();
        m.gone.insert(sha(&files["events.json"]));
        m.on_gone = Some(v2.clone());
    }
    let ing = ingester(&url, 100, vec![target_cfg("main", &dsn)]).await;
    let outcomes = ing.reconcile_region(JP).await;
    match outcome(&outcomes, "main") {
        TargetOutcome::Ingested { content_hash, .. } => assert_eq!(content_hash, &v2.content_hash),
        other => panic!("{other:?}"),
    }
    assert_eq!(digest(&db, "events").await.0, 8);
    dbs.drop_all().await;
}

/// Against a database the old path filled (no `master_ingest_state`, as at
/// the cutover), `min_ratio` compares with the table's live row count: an
/// empty file is refused until allow-shrink names the table.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn min_ratio_uses_live_counts_without_state() {
    let mut dbs = Dbs::new().await;
    let (dsn, db) = dbs.create("ing_live").await;
    let (url, mock) = mock_registry("pg").await;
    let files = fixture();
    old_path_ingest(&db, &files).await;
    let musics = digest(&db, "musics").await;
    assert_eq!(musics.0, 40);

    let v1_files = with_rows(&files, "musics.json", |rows| rows.clear());
    let v1 = publish(&mock, &v1_files, "1.0.0.1");
    let ing = ingester(&url, 100, vec![target_cfg("main", &dsn)]).await;
    let outcomes = ing.reconcile_region(JP).await;
    match outcome(&outcomes, "main") {
        TargetOutcome::Failed { error } => assert!(error.contains("min_ratio"), "{error}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(digest(&db, "musics").await, musics, "rolled back");

    ing.target("main")
        .unwrap()
        .store_allow_shrink(JP, &v1.content_hash, &["musics".to_string()])
        .await
        .unwrap();
    let outcomes = ing.reconcile_region(JP).await;
    assert!(
        matches!(outcome(&outcomes, "main"), TargetOutcome::Ingested { .. }),
        "{outcomes:?}"
    );
    assert_eq!(digest(&db, "musics").await.0, 0);
    dbs.drop_all().await;
}

/// A column with a DEFAULT that no row of a file carries gets the default,
/// as the old path's INSERT (which omitted the column) gave it.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn absent_keys_take_the_column_default_like_the_old_path() {
    let mut dbs = Dbs::new().await;
    let (dsn, db) = dbs.create("ing_def_new").await;
    let (_, old) = dbs.create("ing_def_old").await;
    for conn in [&db, &old] {
        conn.execute_unprepared("ALTER TABLE musics ALTER COLUMN lyricist SET DEFAULT 'unknown'")
            .await
            .unwrap();
    }
    let (url, mock) = mock_registry("pg").await;
    let files = with_rows(&fixture(), "musics.json", |rows| {
        for row in rows.iter_mut() {
            row.as_object_mut().unwrap().remove("lyricist");
        }
    });
    publish(&mock, &files, "1.0.0.1");
    old_path_ingest(&old, &files).await;
    let ing = ingester(&url, 100, vec![target_cfg("main", &dsn)]).await;
    let outcomes = ing.reconcile_region(JP).await;
    assert!(
        matches!(outcome(&outcomes, "main"), TargetOutcome::Ingested { .. }),
        "{outcomes:?}"
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM musics WHERE lyricist = 'unknown'"
        )
        .await,
        40
    );
    assert_same_as_old(&old, &db, mapped_tables(&files).values()).await;
    dbs.drop_all().await;
}

/// `resource_box_id` of the jp `resourceboxdetails` rows in serial-id
/// (insertion) order.
async fn resource_box_detail_order(db: &DatabaseConnection) -> Vec<i64> {
    db.query_all_raw(Statement::from_string(
        DbBackend::Postgres,
        "SELECT resource_box_id FROM resourceboxdetails WHERE server_region = 'jp' ORDER BY id",
    ))
    .await
    .unwrap()
    .iter()
    .map(|row| row.try_get_by_index::<i64>(0).unwrap())
    .collect()
}

/// `resourceboxdetails` has no key, and Haruki-Cloud shows a box's contents
/// in serial-id order: rows must be inserted in file order, on the first
/// ingest and on every rewrite, by both ingest paths.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn resource_box_details_keep_the_file_order() {
    let details = |ids: &[i64]| -> Vec<u8> {
        let rows: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| {
                serde_json::json!({"resourceBoxPurpose": "shop_item", "resourceBoxId": id,
                    "resourceType": "jewel", "resourceId": null, "resourceQuantity": id * 10,
                    "resourceLevel": null})
            })
            .collect();
        serde_json::to_vec(&rows).unwrap()
    };
    let first: &[i64] = &[5, 1, 9, 3, 7, 2, 8];
    let second: &[i64] = &[2, 8, 6, 5, 1, 4];
    let mut dbs = Dbs::new().await;
    let (dsn, db) = dbs.create("ing_rbd").await;
    let (_, old) = dbs.create("ing_rbd_old").await;
    let (url, mock) = mock_registry("pg").await;
    let ing = ingester(&url, 100, vec![target_cfg("main", &dsn)]).await;
    for (version, ids) in [("1.0.0.1", first), ("1.0.0.2", second)] {
        let mut files = fixture();
        files.insert("resourceBoxDetails.json".to_string(), details(ids));
        publish(&mock, &files, version);
        let outcomes = ing.reconcile_region(JP).await;
        assert!(
            matches!(outcome(&outcomes, "main"), TargetOutcome::Ingested { .. }),
            "{outcomes:?}"
        );
        assert_eq!(resource_box_detail_order(&db).await, ids, "{version}");
        old_path_ingest(&old, &files).await;
        assert_eq!(
            resource_box_detail_order(&old).await,
            ids,
            "old path {version}"
        );
    }
    dbs.drop_all().await;
}

async fn scalar_text(db: &DatabaseConnection, sql: &str) -> String {
    let row = db
        .query_one_raw(Statement::from_string(DbBackend::Postgres, sql))
        .await
        .unwrap()
        .unwrap();
    row.try_get_by_index::<Option<String>>(0)
        .unwrap()
        .unwrap_or_default()
}

/// Runs `docs/migrations/master_tables.sql` (a psql script) against `dsn`
/// with psql (`HARUKI_TEST_PSQL`, default `psql` on PATH), `vars` as `-v`
/// settings. Its output, stdout then stderr (warnings).
fn apply_master_ddl(dsn: &str, vars: &[&str]) -> String {
    let (ok, text) = run_master_ddl(dsn, vars);
    assert!(ok, "psql failed:\n{text}");
    text
}

/// [`apply_master_ddl`] that may fail: whether psql succeeded, and its output.
fn run_master_ddl(dsn: &str, vars: &[&str]) -> (bool, String) {
    let psql = std::env::var("HARUKI_TEST_PSQL").unwrap_or_else(|_| "psql".to_string());
    let ddl = std::fs::File::open("docs/migrations/master_tables.sql").unwrap();
    let mut cmd = std::process::Command::new(&psql);
    cmd.args(["-X", "-q", "-d", dsn]);
    for var in vars {
        cmd.args(["-v", var]);
    }
    let out = cmd
        .args(["-f", "-"])
        .stdin(ddl)
        .output()
        .unwrap_or_else(|e| panic!("running {psql} (set HARUKI_TEST_PSQL): {e}"));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// The plan line (or output line) that names `object`.
fn plan_line<'a>(plan: &'a str, object: &str) -> &'a str {
    plan.lines()
        .find(|line| line.contains(object))
        .unwrap_or_else(|| panic!("{object} not in\n{plan}"))
}

/// The generated DDL for `create_tables: false` targets
/// (`docs/migrations/master_tables.sql`, written by tools/schemagen) creates
/// every schema_info.json table with the schema's columns, the Ent types and
/// the unique keys, completes a database created before some columns and
/// indexes existed (rebuilding an index a failed concurrent build left
/// invalid, skipping a unique key the rows repeat, dropping a superseded
/// ent-named unique index), changes nothing the second time or in a dry run,
/// and is a database a `create_tables: false` target ingests the same rows
/// into as the typed tables of `create_tables: true`.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN) and psql (HARUKI_TEST_PSQL)
async fn generated_master_ddl_builds_an_ingestable_postgres_database() {
    let schema =
        MasterSchema::parse(&std::fs::read_to_string("schema_info.json").unwrap()).unwrap();
    let mut dbs = Dbs::new().await;
    let (dsn, db) = dbs.create_empty("ing_ddl").await;
    // An older database: `areas` without its later columns and its index but
    // with a superseded ent-named unique key, a create_tables: true key on the
    // generated key's columns and a hand-made index that starts like an ent
    // name; `stamps` whose rows repeat its key; `cards` with the index a
    // failed concurrent build left invalid; `areaitemlevels` without the
    // column its key needs; a table whose names PostgreSQL truncates (its
    // ingest key, a hand-made index with the 30-byte ent prefix, a superseded
    // MD5-shortened ent name).
    const LONG: &str = "mysekaicharactertalkfixturecommonmysekaifixturegroups";
    const LONG_SUPERSEDED: &str = "mysekaicharactertalkfixturecom_e315d7a9f5d03ecc02dace1dbef70db2";
    const LONG_HAND_MADE: &str = "mysekaicharactertalkfixturecom_hand_made";
    db.execute_unprepared(&format!(
        "CREATE TABLE areas (id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, \
         game_id bigint, server_region character varying NOT NULL); \
         INSERT INTO areas (game_id, server_region) VALUES (1, 'jp'); \
         CREATE UNIQUE INDEX area_server_region_game_id ON areas (server_region, game_id); \
         CREATE UNIQUE INDEX areas_ingest_key ON areas (game_id, server_region); \
         CREATE UNIQUE INDEX area_hand_made ON areas (game_id); \
         CREATE TABLE stamps (id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, \
         game_id bigint, server_region character varying NOT NULL); \
         INSERT INTO stamps (game_id, server_region) VALUES (1, 'jp'), (1, 'jp'), (NULL, 'jp'); \
         CREATE TABLE cards (id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, \
         game_id bigint, server_region character varying NOT NULL); \
         INSERT INTO cards (game_id, server_region) VALUES (1, 'jp'), (1, 'jp'); \
         CREATE TABLE areaitemlevels (id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, \
         area_item_id bigint, level bigint, server_region character varying NOT NULL); \
         INSERT INTO areaitemlevels (area_item_id, level, server_region) VALUES (1, 1, 'jp'); \
         CREATE TABLE {LONG} (id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, \
         game_id bigint, server_region character varying NOT NULL); \
         CREATE UNIQUE INDEX {LONG}_ingest_key ON {LONG} (game_id, server_region); \
         CREATE UNIQUE INDEX {LONG_HAND_MADE} ON {LONG} (game_id); \
         CREATE UNIQUE INDEX {LONG_SUPERSEDED} ON {LONG} (server_region, game_id)"
    ))
    .await
    .unwrap();
    assert!(db
        .execute_unprepared(
            "CREATE UNIQUE INDEX CONCURRENTLY card_game_id_server_region \
             ON cards (game_id, server_region)"
        )
        .await
        .is_err());
    db.execute_unprepared("DELETE FROM cards WHERE id = 2")
        .await
        .unwrap();
    // The ingest never takes an invalid index for its key.
    let target = Target::open(target_cfg("main", &dsn), 2).await.unwrap();
    let shapes = target.introspect().await.unwrap();
    let key_sets = |table: &str| {
        shapes[table]
            .unique_sets
            .iter()
            .filter(|set| set.contains("game_id"))
            .count()
    };
    assert_eq!(key_sets("cards"), 0);
    assert_eq!(key_sets("areas"), 3);

    let catalog = "SELECT string_agg(table_name || '.' || column_name || ':' || data_type \
                   || ':' || is_nullable, ',' ORDER BY table_name, column_name) \
                   FROM information_schema.columns WHERE table_schema = 'public'";
    let indexes = "SELECT string_agg(indexdef || ':' || x.indisvalid, ',' ORDER BY indexdef) \
                   FROM pg_indexes p JOIN pg_index x \
                   ON x.indexrelid = (quote_ident(p.schemaname) || '.' || quote_ident(p.indexname))::regclass \
                   WHERE p.schemaname = 'public'";
    let before = (
        scalar_text(&db, catalog).await,
        scalar_text(&db, indexes).await,
    );
    // A dry run (any psql boolean) plans every step, including the
    // duplicate check of a key whose column step 2 has yet to add, and
    // changes nothing. A value that is not a boolean stops the script.
    let plan = apply_master_ddl(&dsn, &["dry_run=on"]);
    for expected in [
        "| add column",
        "| drop invalid index",
        "card_game_id_server_region",
        "| skip unique index: rows repeat its key",
        "| drop superseded unique index",
        "area_server_region_game_id",
        "| create table",
        "dry_run is on, nothing was changed",
    ] {
        assert!(plan.contains(expected), "{expected}\n---\n{plan}");
    }
    let pending = plan_line(
        &plan,
        "areaitemlevel_area_item_id_level_target_unit_server_region",
    );
    assert!(
        pending.contains("(after step 2 adds its columns) (a new ingest key"),
        "{pending}"
    );
    // A unique index on columns a valid unique index already covers is no new
    // ingest key; on a table without one it is.
    assert!(!plan_line(&plan, "area_game_id_server_region").contains("new ingest key"));
    assert!(plan
        .lines()
        .filter(|l| l.contains("card_game_id_server_region"))
        .any(|l| l.contains("(a new ingest key")));
    assert!(plan_line(&plan, LONG_SUPERSEDED).contains("drop superseded unique index"));
    for kept in [
        "areas_ingest_key",
        "area_hand_made",
        LONG_HAND_MADE,
        "_ingest_ke",
    ] {
        assert!(!plan.contains(kept), "{kept}\n{plan}");
    }
    let (ok, text) = run_master_ddl(&dsn, &["dry_run=maybe"]);
    assert!(
        !ok && text.contains("invalid input syntax for type boolean"),
        "{text}"
    );
    assert_eq!(
        (
            scalar_text(&db, catalog).await,
            scalar_text(&db, indexes).await
        ),
        before
    );

    let output = apply_master_ddl(&dsn, &[]);
    assert!(
        output.contains("WARNING:  stamps: unique index stamp_game_id_server_region"),
        "{output}"
    );
    let (columns_once, indexes_once) = (
        scalar_text(&db, catalog).await,
        scalar_text(&db, indexes).await,
    );
    assert!(!indexes_once.contains(":false"), "{indexes_once}");
    for dropped in [
        "area_server_region_game_id",
        LONG_SUPERSEDED,
        "stamp_game_id_server_region",
    ] {
        assert!(!indexes_once.contains(dropped), "{dropped}");
    }
    for kept in [
        "areas_ingest_key",
        "area_hand_made",
        LONG_HAND_MADE,
        "mysekaicharactertalkfixturecommonmysekaifixturegroups_ingest_ke ",
        "CREATE UNIQUE INDEX card_game_id_server_region",
        "CREATE UNIQUE INDEX areaitemlevel_area_item_id_level_target_unit_server_region",
    ] {
        assert!(indexes_once.contains(kept), "{kept}\n{indexes_once}");
    }
    apply_master_ddl(&dsn, &["dry_run=0"]);
    assert_eq!(scalar_text(&db, catalog).await, columns_once);
    assert_eq!(scalar_text(&db, indexes).await, indexes_once);
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM areas").await, 1);

    // Once the rows hold the key, the next run creates the skipped index.
    db.execute_unprepared(&format!(
        "DELETE FROM stamps WHERE id = 2; DROP INDEX areas_ingest_key; DROP INDEX area_hand_made; \
         DROP INDEX {LONG_HAND_MADE}; DROP INDEX \"{LONG}_ingest_key\"; DELETE FROM cards"
    ))
    .await
    .unwrap();
    let output = apply_master_ddl(&dsn, &[]);
    assert!(!output.contains("WARNING"), "{output}");
    assert!(scalar_text(&db, indexes)
        .await
        .contains("CREATE UNIQUE INDEX stamp_game_id_server_region"));
    db.execute_unprepared("DELETE FROM stamps").await.unwrap();

    // One run at a time: a run stops at once while another holds the lock (a
    // dry run takes none).
    let holder = db.begin().await.unwrap();
    holder
        .execute_unprepared("SELECT pg_advisory_xact_lock(hashtext('schemagen:master_tables.sql'))")
        .await
        .unwrap();
    let (ok, text) = run_master_ddl(&dsn, &[]);
    assert!(
        !ok && text.contains("another run holds this database's lock"),
        "{text}"
    );
    apply_master_ddl(&dsn, &["dry_run=1"]);
    holder.rollback().await.unwrap();

    // An index another session is still building concurrently (invalid
    // until it finishes) is left alone, not dropped as a leftover.
    db.execute_unprepared("DROP INDEX card_game_id_server_region")
        .await
        .unwrap();
    let writer = db.begin().await.unwrap();
    writer
        .execute_unprepared("INSERT INTO cards (game_id, server_region) VALUES (7, 'jp')")
        .await
        .unwrap();
    let builder = Database::connect(&dsn).await.unwrap();
    let build = tokio::spawn(async move {
        builder
            .execute_unprepared(
                "CREATE UNIQUE INDEX CONCURRENTLY card_game_id_server_region \
                 ON cards (game_id, server_region)",
            )
            .await
    });
    let progress = "SELECT count(*) FROM pg_stat_progress_create_index p \
                    JOIN pg_class c ON c.oid = p.index_relid \
                    WHERE c.relname = 'card_game_id_server_region'";
    for _ in 0..100 {
        if scalar_i64(&db, progress).await == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        scalar_i64(&db, progress).await,
        1,
        "the build never started"
    );
    let plan = apply_master_ddl(&dsn, &["dry_run=1"]);
    assert!(
        plan_line(&plan, "card_game_id_server_region")
            .contains("skip: another session is building it"),
        "{plan}"
    );
    assert!(!plan.contains("drop invalid index"), "{plan}");
    apply_master_ddl(&dsn, &[]);
    writer.rollback().await.unwrap();
    build.await.unwrap().unwrap();
    let built = scalar_text(&db, indexes).await;
    assert!(
        built.contains("CREATE UNIQUE INDEX card_game_id_server_region")
            && !built.contains(":false"),
        "{built}"
    );

    let mut tables: Vec<&str> = schema.table_names().collect();
    tables.sort();
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'public'"
        )
        .await,
        tables.len() as i64
    );
    for table in &tables {
        let (columns, keys) = schema.table(table).unwrap();
        let mut expected: Vec<String> = columns
            .iter()
            .map(|(column, ty)| {
                let pg = match ty.as_str() {
                    "int64" | "int32" | "int" => "bigint",
                    "float64" | "float32" | "float" => "double precision",
                    "bool" => "boolean",
                    "json.RawMessage" => "jsonb",
                    _ => "character varying",
                };
                let nullable = if column == "server_region" {
                    "NO"
                } else {
                    "YES"
                };
                format!("{column}:{pg}:{nullable}")
            })
            .chain(["id:bigint:NO".to_string()])
            .collect();
        expected.sort();
        let actual = scalar_text(
            &db,
            &format!(
                "SELECT string_agg(column_name || ':' || data_type || ':' || is_nullable, ',' \
                 ORDER BY column_name) FROM information_schema.columns \
                 WHERE table_schema = 'public' AND table_name = '{table}'"
            ),
        )
        .await;
        let mut actual: Vec<&str> = actual.split(',').collect();
        actual.sort();
        assert_eq!(actual, expected, "{table}");
        for key in keys.iter().filter(|k| !k.is_empty()) {
            let cols = key
                .iter()
                .map(|c| if c == "id" { "game_id" } else { c.as_str() })
                .collect::<Vec<_>>()
                .join(", ");
            let found = scalar_i64(
                &db,
                &format!(
                    "SELECT count(*) FROM pg_indexes WHERE schemaname = 'public' \
                     AND tablename = '{table}' \
                     AND indexdef LIKE 'CREATE UNIQUE INDEX % USING btree ({cols})'"
                ),
            )
            .await;
            assert_eq!(found, 1, "{table} ({cols})");
        }
    }

    // A create_tables: false target writes into it what a target with the
    // typed tables gets.
    let (typed_dsn, typed) = dbs.create("ing_ddl_typed").await;
    let (url, mock) = mock_registry("pg").await;
    let files = fixture();
    publish(&mock, &files, "1.0.0.1");
    let ing = ingester(
        &url,
        100,
        vec![target_cfg("main", &dsn), target_cfg("typed", &typed_dsn)],
    )
    .await;
    let outcomes = ing.reconcile_region(JP).await;
    for target in ["main", "typed"] {
        assert!(
            matches!(outcome(&outcomes, target), TargetOutcome::Ingested { .. }),
            "{outcomes:?}"
        );
    }
    assert_same_as_old(&typed, &db, mapped_tables(&files).values()).await;
    dbs.drop_all().await;
}

/// A renamed file (the new name maps to the same table) keeps the table's
/// rows; a vanished file whose table was dropped by hand drops its state.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn renamed_file_keeps_rows_and_dropped_table_is_skipped() {
    let mut dbs = Dbs::new().await;
    let (dsn, db) = dbs.create("ing_ren").await;
    let (url, mock) = mock_registry("pg").await;
    let files = fixture();
    publish(&mock, &files, "1.0.0.1");
    let ing = ingester(&url, 100, vec![target_cfg("main", &dsn)]).await;
    ing.reconcile_region(JP).await;
    let tags = digest(&db, "musictags").await;
    assert!(tags.0 > 0);
    let state = |db: DatabaseConnection, file: &'static str| async move {
        scalar_i64(
            &db,
            &format!("SELECT count(*) FROM master_ingest_state WHERE file = '{file}'"),
        )
        .await
    };

    let mut renamed = files.clone();
    let bytes = renamed.remove("musicTags.json").unwrap();
    renamed.insert("musicTag.json".into(), bytes);
    for (i, version) in ["1.0.0.2", "1.0.0.3"].into_iter().enumerate() {
        let v = with_rows(&renamed, "events.json", |rows| {
            rows[0]["name"] = serde_json::json!(format!("v{i}"));
        });
        publish(&mock, &v, version);
        let outcomes = ing.reconcile_region(JP).await;
        assert!(
            matches!(
                outcome(&outcomes, "main"),
                TargetOutcome::Ingested { removed: 0, .. }
            ),
            "{outcomes:?}"
        );
        assert_eq!(digest(&db, "musictags").await, tags, "{version}");
        assert_eq!(state(db.clone(), "musicTags.json").await, 0);
        assert_eq!(state(db.clone(), "musicTag.json").await, 1);
    }

    // ngWords vanishes twice, but its table was dropped in between.
    let mut without_profiles = renamed.clone();
    without_profiles.remove("ngWords.json");
    publish(&mock, &without_profiles, "1.0.0.4");
    ing.reconcile_region(JP).await;
    db.execute_unprepared("DROP TABLE ngwords").await.unwrap();
    let v5 = with_rows(&without_profiles, "events.json", |rows| {
        rows[0]["name"] = serde_json::json!("v5");
    });
    publish(&mock, &v5, "1.0.0.5");
    let outcomes = ing.reconcile_region(JP).await;
    assert!(
        matches!(
            outcome(&outcomes, "main"),
            TargetOutcome::Ingested { removed: 0, .. }
        ),
        "{outcomes:?}"
    );
    assert_eq!(state(db.clone(), "ngWords.json").await, 0);
    dbs.drop_all().await;
}

/// The region lock is keyed by database, not target name: a second target
/// (another deployment) on the same database is busy while one runs.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn region_lock_is_per_database() {
    let mut dbs = Dbs::new().await;
    let (dsn, _db) = dbs.create("ing_lock").await;
    let (dsn_other, _other) = dbs.create("ing_lock_other").await;
    let a = Target::open(target_cfg("a", &dsn), 3).await.unwrap();
    let b = Target::open(target_cfg("b", &dsn), 3).await.unwrap();
    let c = Target::open(target_cfg("c", &dsn_other), 3).await.unwrap();
    let held = a.try_lock(JP).await.unwrap();
    assert!(held.is_some());
    assert!(b.try_lock(JP).await.unwrap().is_none(), "same database");
    assert!(b.try_lock(ServerRegion::En).await.unwrap().is_some());
    assert!(c.try_lock(JP).await.unwrap().is_some(), "other database");
    drop(held);
    let mut free = false;
    for _ in 0..50 {
        if b.try_lock(JP).await.unwrap().is_some() {
            free = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(free, "released on drop");
    drop((a, b, c));
    dbs.drop_all().await;
}

// ---------------------------------------------------------------- without a database

fn lazy_target(name: &str) -> Arc<Target> {
    let schema =
        MasterSchema::parse(&std::fs::read_to_string("schema_info.json").unwrap()).unwrap();
    let db = sea_orm::DatabaseConnection::default();
    Arc::new(Target::with_db(target_cfg(name, "postgres://unused/x"), schema, db).unwrap())
}

#[tokio::test]
async fn refuses_an_fs_registry() {
    let (url, _mock) = mock_registry("fs").await;
    let ing = Ingester::with_targets(ingest_cfg(&url, 25), vec![lazy_target("main")]);
    let err = ing.check_registry().await.unwrap_err().to_string();
    assert!(err.contains("blob_store: pg"), "{err}");
    let outcomes = ing.reconcile_region(JP).await;
    match outcome(&outcomes, "main") {
        TargetOutcome::Skipped { reason } => assert!(reason.contains("requires pg"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn webhook_is_off_without_a_token_and_validates_input() {
    let (url, _mock) = mock_registry("pg").await;
    let mut cfg = ingest_cfg(&url, 25);
    cfg.webhook_token.clear();
    let off = Arc::new(Ingester::with_targets(cfg, vec![lazy_target("main")]));
    let base = serve(super::http::router(off)).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/internal/master-updated"))
        .bearer_auth("")
        .json(&serde_json::json!({"server": "jp"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);

    let on = Arc::new(Ingester::with_targets(
        ingest_cfg(&url, 25),
        vec![lazy_target("main")],
    ));
    let base = serve(super::http::router(on)).await;
    for body in [serde_json::json!({"server": "xx"}), serde_json::json!({})] {
        let resp = client
            .post(format!("{base}/internal/master-updated"))
            .bearer_auth("hook-token")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "{body}");
    }
    let resp = client
        .post(format!("{base}/v1/ingest/main/jp/allow-shrink"))
        .bearer_auth("hook-token")
        .json(&serde_json::json!({"contentHash": "not-hex", "tables": ["cards"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let resp = client
        .post(format!("{base}/v1/ingest/main/jp/allow-shrink"))
        .bearer_auth("hook-token")
        .json(&serde_json::json!({"contentHash": "ab".repeat(32), "tables": ["noSuchTable"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn blob_reader_verifies_digest_and_reports_gone() {
    use std::io::Read;
    let (url, mock) = mock_registry("pg").await;
    let client = super::RegistryClient::new(&url);
    let good = b"[{\"id\":1}]".to_vec();
    let digest = sha(&good);
    mock.lock().blobs.insert(digest.clone(), good.clone());
    let mut reader = client
        .open_blob(JP, &digest, good.len() as u64)
        .await
        .unwrap();
    let body = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        reader.read_to_end(&mut out).map(|_| out)
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(body, good);

    // Bytes that do not match the digest fail at the end of the stream.
    let wrong = "ab".repeat(32);
    mock.lock().blobs.insert(wrong.clone(), good.clone());
    let mut reader = client
        .open_blob(JP, &wrong, good.len() as u64)
        .await
        .unwrap();
    let read = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        reader.read_to_end(&mut out)
    })
    .await
    .unwrap();
    assert!(read.is_err());

    let missing = client.open_blob(JP, &"cd".repeat(32), 1).await;
    assert!(missing
        .err()
        .unwrap()
        .downcast_ref::<super::registry_client::Gone>()
        .is_some());
}

#[test]
fn plan_uses_the_matching_unique_index_and_hashes_the_mapping() {
    let target = lazy_target("main");
    let (cols, _) = target.schema.table("cards").unwrap();
    let mut shape = TableShape::default();
    for col in cols.keys() {
        shape.columns.insert(col.clone(), "text".into());
    }
    let plan_without_index = target.plan("cards", &shape).unwrap();
    assert!(plan_without_index.key.is_none());
    shape
        .unique_sets
        .push(["game_id", "server_region"].map(String::from).into());
    let plan = target.plan("cards", &shape).unwrap();
    assert_eq!(plan.key.as_deref(), Some(&["game_id".to_string()][..]));
    assert!(plan.has_region);
    assert!(!plan.cols.contains_key("server_region"));
    assert_ne!(plan.mapping_hash, plan_without_index.mapping_hash);
    assert_eq!(
        target.plan("cards", &shape).unwrap().mapping_hash,
        plan.mapping_hash
    );

    shape.columns.remove("prefix");
    let narrower = target.plan("cards", &shape).unwrap();
    assert!(!narrower.cols.contains_key("prefix"));
    assert_ne!(narrower.mapping_hash, plan.mapping_hash);

    let mut raw_cfg = target.cfg.clone();
    raw_cfg.raw = true;
    let schema =
        MasterSchema::parse(&std::fs::read_to_string("schema_info.json").unwrap()).unwrap();
    let raw_target =
        Target::with_db(raw_cfg, schema, sea_orm::DatabaseConnection::default()).unwrap();
    assert_ne!(
        raw_target.plan("cards", &shape).unwrap().mapping_hash,
        narrower.mapping_hash
    );

    assert_ne!(
        Target::skip_hash(Some("cards"), "not-selected"),
        Target::skip_hash(None, "unmapped")
    );
}

#[test]
fn only_cards_mapping_hash_carries_a_value_transform() {
    let target = lazy_target("main");
    let plan_hash = |table: &str| {
        let (cols, _) = target.schema.table(table).unwrap();
        let mut shape = TableShape::default();
        for col in cols.keys() {
            shape.columns.insert(col.clone(), "text".into());
        }
        if table == "cards" {
            shape
                .columns
                .insert("card_parameters".into(), "jsonb".into());
        }
        shape
            .unique_sets
            .push(["game_id", "server_region"].map(String::from).into());
        target.plan(table, &shape).unwrap().mapping_hash
    };
    // Hashes of the same shapes before the cards transform (ENGINE_VERSION
    // 1): other tables keep theirs, so a deploy rewrites cards.json only.
    assert_eq!(
        plan_hash("musics"),
        "b40101739745530a9e2f0a9b751d97a6884b6aaadfa728a7ac4e0d4b17928d5c"
    );
    assert_eq!(
        plan_hash("cardrarities"),
        "05bf5e7c8324f0e4b34eef869db35cbe203ba818399d159fa96f80bc3fee99f5"
    );
    assert_ne!(
        plan_hash("cards"),
        "9dba568ffd7405291154893d04b8061b8fecfc174aaca0ed541330a29dc933ed"
    );
    let with_transform: Vec<&str> = target
        .schema
        .table_names()
        .filter(|t| crate::ingest_engine::table_transform_tag(t).is_some())
        .collect();
    assert_eq!(with_transform, ["cards"]);
}

#[test]
fn blueprint_shops_use_the_lottery_type_without_a_game_id() {
    let target = lazy_target("main");
    let (cols, _) = target.schema.table("mysekaiblueprintshops").unwrap();
    assert!(!cols.contains_key("game_id"));
    let mut shape = TableShape::default();
    for col in cols.keys() {
        shape.columns.insert(col.clone(), "text".into());
    }
    shape.unique_sets.push(
        ["mysekai_blueprint_shop_item_lottery_type", "server_region"]
            .map(String::from)
            .into(),
    );
    assert_eq!(
        target.plan("mysekaiblueprintshops", &shape).unwrap().key,
        Some(vec!["mysekai_blueprint_shop_item_lottery_type".into()])
    );
}

#[test]
fn plan_keys_areaitemlevels_on_target_unit() {
    // JP 7.0.0.13 repeats (areaItemId, level) per targetUnit; the old index no
    // longer matches the schema key, so a target still on it falls back to
    // delete + insert instead of a colliding upsert.
    let target = lazy_target("main");
    let (cols, _) = target.schema.table("areaitemlevels").unwrap();
    let mut shape = TableShape::default();
    for col in cols.keys() {
        shape.columns.insert(col.clone(), "text".into());
    }
    shape.unique_sets.push(
        ["area_item_id", "level", "server_region"]
            .map(String::from)
            .into(),
    );
    assert!(target.plan("areaitemlevels", &shape).unwrap().key.is_none());
    shape.unique_sets.push(
        ["area_item_id", "level", "target_unit", "server_region"]
            .map(String::from)
            .into(),
    );
    let plan = target.plan("areaitemlevels", &shape).unwrap();
    assert_eq!(
        plan.key.as_deref(),
        Some(&["area_item_id", "level", "target_unit"].map(String::from)[..])
    );
}

#[test]
fn target_table_lists_resolve_and_validate() {
    let schema =
        || MasterSchema::parse(&std::fs::read_to_string("schema_info.json").unwrap()).unwrap();
    let db = sea_orm::DatabaseConnection::default;
    let mut cfg = target_cfg("t", "postgres://unused/x");
    cfg.tables = TableSelection::List(vec!["cards".into(), "musicTags.json".into()]);
    cfg.required_tables = TableSelection::Keyword("default".into());
    let t = Target::with_db(cfg.clone(), schema(), db()).unwrap();
    assert!(t.is_selected("cards") && t.is_selected("musictags") && !t.is_selected("events"));
    // The default required list is narrowed to the allow-list.
    assert_eq!(t.required().iter().collect::<Vec<_>>(), vec!["cards"]);
    assert!(t.is_protected("events"), "prune protect list");
    assert!(!t.is_protected("musictags"));

    cfg.tables = TableSelection::List(vec!["noSuchTable".into()]);
    assert!(Target::with_db(cfg.clone(), schema(), db()).is_err());
    cfg.tables = TableSelection::Keyword("everything".into());
    assert!(Target::with_db(cfg.clone(), schema(), db()).is_err());
    cfg.tables = TableSelection::default();
    cfg.min_ratio = 1.5;
    assert!(Target::with_db(cfg, schema(), db()).is_err());
}

#[test]
fn config_validation() {
    let mut cfg = ingest_cfg("http://r", 25);
    assert!(super::validate(&cfg).is_err(), "no targets");
    cfg.targets = vec![
        target_cfg("a", "postgres://x/y"),
        target_cfg("a", "postgres://x/z"),
    ];
    assert!(super::validate(&cfg).is_err(), "duplicate name");
    cfg.targets[1].name = "bad name".into();
    assert!(super::validate(&cfg).is_err());
    cfg.targets[1].name = "b".into();
    super::validate(&cfg).unwrap();
    // The same database under another spelling is refused.
    for dsn in [
        "postgres://x/y",
        "postgres://u:p@X:5432/y",
        "postgresql://other@x/y?sslmode=disable",
    ] {
        cfg.targets[1].dsn = dsn.into();
        assert!(super::validate(&cfg).is_err(), "{dsn}");
    }
    cfg.targets[1].dsn = "postgres://x:5433/y".into();
    super::validate(&cfg).unwrap();
    cfg.targets[1].dsn = "postgres://x/z".into();
    cfg.parse_concurrency = 0;
    assert!(super::validate(&cfg).is_err());
}

#[test]
fn database_identity_normalizes_dsns() {
    use super::database_identity as id;
    assert_eq!(id("postgres://u:p@LocalHost/db"), "localhost:5432/db");
    assert_eq!(id("postgres://u@127.0.0.1:5432/db"), "localhost:5432/db");
    assert_eq!(id("postgres://u@[::1]/db"), "localhost:5432/db");
    assert_eq!(
        id("postgres:///db?host=/run/postgresql&port=5433"),
        "/run/postgresql:5433/db"
    );
    assert_eq!(id("postgres://haruki@h/"), "h:5432/haruki");
    assert_eq!(id("  not a url "), "not a url");
}

#[test]
fn typed_table_ddl_matches_the_ent_shape() {
    let schema =
        MasterSchema::parse(&std::fs::read_to_string("schema_info.json").unwrap()).unwrap();
    let ddl = typed_table_ddl(&schema, "areaitems").unwrap();
    assert!(ddl.contains("id bigserial PRIMARY KEY"));
    assert!(ddl.contains("\"server_region\" text NOT NULL"));
    assert!(ddl.contains("(\"game_id\", \"server_region\")"), "{ddl}");
    let ddl = typed_table_ddl(&schema, "ngwords").unwrap();
    assert!(!ddl.contains("UNIQUE"));
    assert!(typed_table_ddl(&schema, "nope").is_none());
}

/// Synthetic `resourceBoxes.json` with `n` rows (~75 staging INSERTs for
/// 150k rows, like TW/KR/CN `costume3ds.json`).
fn many_resource_boxes(n: usize) -> Vec<u8> {
    let purposes = [
        "ad_reward",
        "mission_reward",
        "shop_item",
        "event_ranking_reward",
    ];
    let rows: Vec<serde_json::Value> = (0..n)
        .map(|i| {
            let purpose = purposes[i % purposes.len()];
            let id = i / purposes.len() + 1;
            serde_json::json!({"resourceBoxPurpose": purpose, "id": id,
                "resourceBoxType": "expand", "description": format!("box {i}"),
                "details": [{"resourceBoxPurpose": purpose, "resourceBoxId": id, "seq": 1,
                             "resourceType": "jewel", "resourceId": 1,
                             "resourceQuantity": i % 100 + 1}]})
        })
        .collect();
    serde_json::to_vec(&rows).unwrap()
}

/// Prepared statements and memory-context bytes of every connection in a
/// target's pool, read on each connection itself (a backend's memory
/// contexts are only visible to its own session). Every idle connection is
/// held at once so each is inspected.
async fn pool_backend_memory(target: &Target) -> Vec<(i64, i64)> {
    let pool = target.db.get_postgres_connection_pool();
    let mut conns = Vec::new();
    for _ in 0..pool.num_idle() {
        conns.push(pool.acquire().await.unwrap());
    }
    let mut out = Vec::new();
    for conn in &mut conns {
        // Unnamed statements: the probe itself leaves nothing behind.
        let prepared: i64 = sea_orm::sqlx::query_scalar(
            "SELECT count(*) FROM pg_prepared_statements WHERE NOT from_sql",
        )
        .persistent(false)
        .fetch_one(&mut **conn)
        .await
        .unwrap();
        let bytes: i64 = sea_orm::sqlx::query_scalar(
            "SELECT sum(total_bytes)::bigint FROM pg_backend_memory_contexts",
        )
        .persistent(false)
        .fetch_one(&mut **conn)
        .await
        .unwrap();
        out.push((prepared, bytes));
    }
    out
}

/// A first ingest over a database the old path filled keeps each backend of
/// the target's pool bounded: no prepared statement outlives the next one,
/// staged (a transaction per file) or not (one transaction). With sqlx's
/// statement cache disabled, every staging INSERT (up to 65535 parameters,
/// ~640 KB of plan source each) stayed prepared in its backend for the
/// connection's lifetime: a TW first ingest grew one backend to 520 MB.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn first_ingest_keeps_backend_memory_bounded() {
    /// Memory contexts of an ingest backend after the run: measured at
    /// 3-12 MiB; the leak left 271 statements and 145 MiB here (290 MiB of
    /// contexts, 368 MB RSS on real TW data).
    const LIMIT: i64 = 24 * 1024 * 1024;
    let mut dbs = Dbs::new().await;
    for (label, stage_tables) in [("staged", 0), ("one transaction", 1000)] {
        let (dsn, db) = dbs.create("ing_pgmem").await;
        let mut files = fixture();
        files.insert("resourceBoxes.json".into(), many_resource_boxes(150_000));
        old_path_ingest(&db, &files).await;
        let (url, mock) = mock_registry("pg").await;
        publish(&mock, &files, "1.0.0.1");
        let ing = ingester(&url, stage_tables, vec![target_cfg("main", &dsn)]).await;
        let outcomes = ing.reconcile_region(JP).await;
        let (_, _, staged) = written(outcome(&outcomes, "main"));
        assert_eq!(staged, stage_tables == 0, "{label}");
        let backends = pool_backend_memory(ing.target("main").unwrap()).await;
        eprintln!("{label}: (prepared statements, context bytes) per backend: {backends:?}");
        assert!(!backends.is_empty(), "{label}");
        for (prepared, bytes) in backends {
            assert!(
                prepared <= super::target::STATEMENT_CACHE_CAPACITY as i64,
                "{label}: {prepared} prepared statements left in a backend"
            );
            assert!(bytes < LIMIT, "{label}: backend holds {bytes} bytes");
        }
        assert_eq!(digest(&db, "resourceboxes").await.0, 150_000, "{label}");
    }
    dbs.drop_all().await;
}

/// The optional session guards reach every connection of the target's pool.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn session_guards_apply_to_target_connections() {
    let mut dbs = Dbs::new().await;
    let (dsn, _db) = dbs.create("ing_guard").await;
    let mut cfg = target_cfg("main", &dsn);
    cfg.statement_timeout_secs = Some(7);
    cfg.idle_in_transaction_timeout_secs = Some(90);
    let target = Target::open(cfg, 2).await.unwrap();
    let row = target
        .db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT current_setting('statement_timeout') AS s, \
             current_setting('idle_in_transaction_session_timeout') AS i",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get::<String>("", "s").unwrap(), "7s");
    assert_eq!(row.try_get::<String>("", "i").unwrap(), "90s");
    drop(target);
    dbs.drop_all().await;
}

// `/metrics` takes the webhook token, or the one the binary passes
// (backend.internal_token); each target's run result is counted.
#[tokio::test]
async fn metrics_are_gated_and_runs_counted() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let (url, _mock) = mock_registry("fs").await;
    let ing = Arc::new(Ingester::with_targets(
        ingest_cfg(&url, 25),
        vec![lazy_target("main")],
    ));
    ing.reconcile_region(JP).await;
    assert_eq!(
        capture.counter(
            names::INGEST_RUNS,
            &[("target", "main"), ("region", "jp"), ("result", "skipped")]
        ),
        1
    );
    assert_eq!(
        capture.histogram_count(names::INGEST_RUN_DURATION, &[("region", "jp")]),
        1
    );

    let client = reqwest::Client::new();
    let status = |base: String, token: &'static str| {
        let client = client.clone();
        async move {
            client
                .get(format!("{base}/metrics"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    let base = serve(super::http::router(ing.clone())).await;
    assert_eq!(status(base.clone(), "wrong").await, 401);
    assert_eq!(status(base, "hook-token").await, 200);
    let base = serve(super::http::router_with_metrics(
        ing.clone(),
        "internal".to_string(),
    ))
    .await;
    assert_eq!(status(base.clone(), "hook-token").await, 401);
    assert_eq!(status(base, "internal").await, 200);
    let base = serve(super::http::router_with_metrics(ing, String::new())).await;
    assert_eq!(status(base, "").await, 404);
}

// ---------------------------------------------------------------- local source

/// A master directory with `files` and a version file at `data_version`.
fn local_dir(files: &BTreeMap<String, Vec<u8>>, data_version: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("haruki_ingest_dir_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("master")).unwrap();
    write_local(&root, files, data_version);
    root
}

fn write_local(root: &std::path::Path, files: &BTreeMap<String, Vec<u8>>, data_version: &str) {
    for (name, bytes) in files {
        std::fs::write(root.join("master").join(name), bytes).unwrap();
    }
    std::fs::write(
        root.join("version.json"),
        format!(
            r#"{{"appVersion":"6.0.0","appHash":"h","dataVersion":"{data_version}","assetVersion":"{data_version}","cdnVersion":0}}"#
        ),
    )
    .unwrap();
}

fn local_source(root: &std::path::Path) -> super::IngestSource {
    super::IngestSource::Local(super::LocalSource::new([(
        JP,
        super::LocalDir {
            master_dir: root.join("master").to_string_lossy().into_owned(),
            version_path: root.join("version.json").to_string_lossy().into_owned(),
        },
    )]))
}

/// A source that runs `update` once, right after handing out its first
/// manifest (an update lands while a run reads the directory), and counts
/// the manifests it handed out.
struct MovesAfterManifest {
    inner: super::IngestSource,
    update: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    manifests: std::sync::atomic::AtomicUsize,
}

impl MovesAfterManifest {
    fn new(inner: super::IngestSource, update: impl FnOnce() + Send + 'static) -> Self {
        Self {
            inner,
            update: parking_lot::Mutex::new(Some(Box::new(update))),
            manifests: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn manifests(&self) -> usize {
        self.manifests.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl super::ManifestSource for MovesAfterManifest {
    fn kind(&self) -> &'static str {
        self.inner.kind()
    }

    async fn ready(&self) -> Result<(), String> {
        self.inner.ready().await
    }

    async fn current(&self, region: ServerRegion) -> anyhow::Result<Option<MasterManifest>> {
        let manifest = self.inner.current(region).await;
        self.manifests
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let update = self.update.lock().take();
        if let Some(update) = update {
            update();
        }
        manifest
    }
}

impl super::BlobSource for MovesAfterManifest {
    async fn open_blob(
        &self,
        region: ServerRegion,
        file: &MasterManifestFile,
    ) -> anyhow::Result<super::registry_client::BlobReader> {
        self.inner.open_blob(region, file).await
    }
}

/// Without files (the producer has not written its first dump) a local
/// region is not published yet; without its directory it is unavailable.
/// Neither touches the target. `/health` names no registry.
#[tokio::test]
async fn local_source_skips_until_the_directory_has_files() {
    let root = local_dir(&BTreeMap::new(), "1.0.0.1");
    let mut cfg = ingest_cfg("", 25);
    cfg.source = crate::config::IngestSourceKind::Local;
    super::validate(&IngestConfig {
        targets: vec![target_cfg("main", "postgres://unused/x")],
        ..cfg.clone()
    })
    .unwrap();
    let ing = Arc::new(Ingester::with_source(
        cfg,
        vec![lazy_target("main")],
        local_source(&root),
    ));
    ing.check_source().await.unwrap();
    let outcomes = ing.reconcile_region(JP).await;
    assert_eq!(
        outcome(&outcomes, "main"),
        &TargetOutcome::Skipped {
            reason: "region not published".into()
        }
    );
    std::fs::remove_dir_all(root.join("master")).unwrap();
    let outcomes = ing.reconcile_region(JP).await;
    match outcome(&outcomes, "main") {
        TargetOutcome::Skipped { reason } => assert!(
            reason.starts_with("local master directory unavailable: "),
            "{reason}"
        ),
        other => panic!("{other:?}"),
    }
    let base = serve(super::http::router(ing)).await;
    let health: serde_json::Value = reqwest::get(format!("{base}/health"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["registry"], serde_json::Value::Null);
    assert_eq!(health["source"], "local");
    std::fs::remove_dir_all(root).unwrap();
}

/// A local directory the producer is writing (a `*.json` newer than the
/// version file) is `waiting`, not skipped: nothing is read, the target is
/// not touched, and `/health` stays `ok`. Once the version file is written
/// last, the region is read again.
#[tokio::test]
async fn local_source_waits_while_the_directory_is_written() {
    let mut files = BTreeMap::new();
    files.insert("cards.json".to_string(), b"[]".to_vec());
    files.insert("events.json".to_string(), b"[]".to_vec());
    let root = local_dir(&files, "1.0.0.1");
    let mut cfg = ingest_cfg("", 25);
    cfg.source = crate::config::IngestSourceKind::Local;
    let ing = Arc::new(Ingester::with_source(
        cfg,
        vec![lazy_target("main")],
        local_source(&root),
    ));
    // The previous version's version file, then one new table renamed in.
    let an_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for name in ["master/cards.json", "master/events.json", "version.json"] {
        std::fs::File::options()
            .write(true)
            .open(root.join(name))
            .unwrap()
            .set_modified(an_hour_ago)
            .unwrap();
    }
    std::fs::write(root.join("master/cards.json"), b"[{\"id\":1}]").unwrap();

    let outcomes = ing.reconcile_region(JP).await;
    let waiting = outcome(&outcomes, "main");
    match waiting {
        TargetOutcome::Waiting { reason } => assert!(
            reason.starts_with("master directory is not settled: cards.json is newer"),
            "{reason}"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(waiting.label(), "waiting");
    let base = serve(super::http::router(ing.clone())).await;
    let health: serde_json::Value = reqwest::get(format!("{base}/health"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["targets"]["main"]["jp"]["outcome"], "waiting");

    // The update completes (version file last): the run reaches the target
    // (which has no database here, so it fails preparing).
    write_local(&root, &files, "1.0.0.2");
    let outcomes = ing.reconcile_region(JP).await;
    assert!(
        matches!(outcome(&outcomes, "main"), TargetOutcome::Failed { .. }),
        "{outcomes:?}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// A registry source's `/health` keeps its keys and order (no `source`).
#[tokio::test]
async fn registry_source_health_is_unchanged() {
    let (url, _mock) = mock_registry("pg").await;
    let ing = Arc::new(Ingester::with_targets(
        ingest_cfg(&url, 25),
        vec![lazy_target("main")],
    ));
    let base = serve(super::http::router(ing)).await;
    let body = reqwest::get(format!("{base}/health"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(
        body,
        format!(r#"{{"status":"ok","version":"{version}","registry":"{url}","targets":{{}}}}"#)
    );
}

/// Ingesting a master directory directly writes exactly the rows a
/// registry-fed ingest of the same files writes; an update rewrites only the
/// changed file; a file changed after the manifest was built restarts the
/// run (through `reconcile_region`) from the directory's new state.
#[tokio::test]
#[ignore] // Requires PostgreSQL (HARUKI_TEST_INGEST_DSN)
async fn local_source_matches_the_registry_postgres() {
    let mut dbs = Dbs::new().await;
    let (dsn_reg, db_reg) = dbs.create("ing_reg").await;
    let (dsn_loc, db_loc) = dbs.create("ing_loc").await;
    let (url, mock) = mock_registry("pg").await;
    let files = fixture();
    let mapped = mapped_tables(&files);
    let v1 = publish(&mock, &files, "1.0.0.1");
    let root = local_dir(&files, "1.0.0.1");

    let registry = ingester(&url, 8, vec![target_cfg("main", &dsn_reg)]).await;
    let mut cfg = ingest_cfg("", 8);
    cfg.source = crate::config::IngestSourceKind::Local;
    let target = Arc::new(Target::open(target_cfg("main", &dsn_loc), 5).await.unwrap());
    let local = Ingester::with_source(cfg, vec![target], local_source(&root));

    let from_registry = registry.reconcile_region(JP).await;
    let from_dir = local.reconcile_region(JP).await;
    assert_eq!(
        written(outcome(&from_dir, "main")),
        written(outcome(&from_registry, "main"))
    );
    match outcome(&from_dir, "main") {
        TargetOutcome::Ingested {
            content_hash,
            data_version,
            ..
        } => {
            assert_eq!(content_hash, &v1.content_hash);
            assert_eq!(data_version, "1.0.0.1");
        }
        other => panic!("{other:?}"),
    }
    for table in mapped.values() {
        let expected = digest(&db_reg, table).await;
        assert!(expected.0 > 0, "{table}");
        assert_eq!(digest(&db_loc, table).await, expected, "{table}");
    }
    assert!(matches!(
        outcome(&local.reconcile_region(JP).await, "main"),
        TargetOutcome::UpToDate { .. }
    ));

    // An update: only the changed file is written.
    let v2_files = with_rows(&files, "cards.json", |rows| {
        rows.pop();
        rows[0]["prefix"] = serde_json::json!("changed prefix");
    });
    publish(&mock, &v2_files, "1.0.0.2");
    write_local(&root, &v2_files, "1.0.0.2");
    registry.reconcile_region(JP).await;
    let outcomes = local.reconcile_region(JP).await;
    assert_eq!(written(outcome(&outcomes, "main")), (1, 0, false));
    assert_eq!(
        digest(&db_loc, "cards").await,
        digest(&db_reg, "cards").await
    );

    // An update lands right after a run took its manifest: reading the
    // changed file is Gone, the targets abandon, and the run restarts once
    // from the new directory state and ingests it.
    let v3_files = with_rows(&v2_files, "events.json", |rows| rows.truncate(8));
    let v4_files = with_rows(&v2_files, "events.json", |rows| rows.truncate(6));
    write_local(&root, &v3_files, "1.0.0.3");
    let update_root = root.clone();
    let source = MovesAfterManifest::new(local_source(&root), move || {
        write_local(&update_root, &v4_files, "1.0.0.4")
    });
    let outcomes = super::run::reconcile_region(
        &source,
        &local.targets,
        JP,
        local.config.stage_tables,
        local.config.stage_bytes,
    )
    .await;
    assert_eq!(source.manifests(), 2, "one restart");
    let v4 = sekai_core::manifest::build_master_manifest(
        JP,
        &root.join("master").to_string_lossy(),
        &root.join("version.json").to_string_lossy(),
    )
    .unwrap();
    match outcome(&outcomes, "main") {
        TargetOutcome::Ingested {
            content_hash,
            data_version,
            written,
            ..
        } => {
            assert_eq!(content_hash, &v4.content_hash);
            assert_eq!(data_version, "1.0.0.4");
            assert_eq!(*written, 1);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(digest(&db_loc, "events").await.0, 6);

    std::fs::remove_dir_all(root).unwrap();
    dbs.drop_all().await;
}
