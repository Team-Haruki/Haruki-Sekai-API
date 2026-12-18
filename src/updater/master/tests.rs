use axum::body::Body;
use axum::extract::State;
use axum::http::Response;
use axum::Router;
use serde_json::Value as JsonValue;

use std::path::Path;

use super::asset_updater::is_region_disabled_conflict;
use super::download::DECODE_GATE;
use super::versions::check_nuverse_versions;
use super::*;
use crate::client::version_file::{
    adopt_decision, adopt_peer_app_identity, existing_or_non_empty, merge_version_state,
    non_empty_or_existing, persist_app_identity, persist_version_file, AdoptDecision,
};
use crate::client::{AccountSession, LoginResponse, SekaiClient, VersionEvent, VersionState};
use crate::config::{MasterRemoteSourceConfig, ServerConfig};
use crate::error::AppError;
use crate::upstream::{InternalApiResponse, LoginProbeResponse};

/// The pipeline's stages, called one part at a time as the tests used to
/// (the production path runs them all in `produce`).
impl MasterUpdater {
    /// Download, decode and the file stages (prune, ingest).
    async fn update_master_data(
        &self,
        payloads: &dyn PayloadSource,
        login: &LoginResponse,
    ) -> Result<(), AppError> {
        let produced = self.download_master_data(payloads, login).await?;
        let mut publication = Publication {
            produced: Some(produced),
            dump: dump_version(self.ctx.protocol().master_source(), login),
            ..Publication::default()
        };
        self.publisher
            .run(&mut publication)
            .await
            .map_err(|e| e.error)
    }

    /// The version stage onwards for `login` (no new files).
    async fn save_publish_and_notify(
        &self,
        current: VersionInfo,
        login: &LoginResponse,
        remote_app: Option<&AppIdentity>,
        notify_peers: bool,
    ) -> Result<(), AppError> {
        let mut publication = Publication {
            version: Some(VersionUpdate {
                adopt: remote_app.map(|app| AdoptIdentity {
                    identity: app.clone(),
                    source: "account node",
                }),
                version: VersionInfo {
                    app_version: current.app_version,
                    app_hash: current.app_hash,
                    data_version: login.data_version.clone(),
                    asset_version: login.asset_version.clone(),
                    asset_hash: login.asset_hash.clone(),
                    cdn_version: login.cdn_version,
                },
            }),
            notify: notify_peers,
            ..Publication::default()
        };
        self.publisher
            .run(&mut publication)
            .await
            .map_err(|e| e.error)
    }

    /// The version stage alone: the merged state as written.
    async fn save_and_apply_version(&self, version: &VersionInfo) -> Result<VersionInfo, AppError> {
        let mut publication = Publication {
            version: Some(VersionUpdate {
                adopt: None,
                version: version.clone(),
            }),
            ..Publication::default()
        };
        self.publisher
            .run(&mut publication)
            .await
            .map_err(|e| e.error)?;
        Ok(publication.published.unwrap())
    }

    async fn notify_sync_peers(&self, data_version: &str) {
        notify_sync_peers(
            &reqwest::Client::new(),
            self.region,
            &self.ctx.config().master_sync.notify,
            data_version,
        )
        .await;
    }

    /// The asset updater calls, awaited (production starts them in the
    /// background: `AssetUpdaterNotifier::notify`).
    async fn call_all_asset_updaters(
        &self,
        asset_version: &str,
        asset_hash: &str,
        app_version: &str,
    ) {
        self.asset_updaters
            .call_all(&AssetUpdaterPayload::new(
                self.region,
                asset_version,
                asset_hash,
                app_version,
            ))
            .await;
    }
}

const KEY: &str = "00112233445566778899aabbccddeeff";
const IV: &str = "ffeeddccbbaa99887766554433221100";

#[derive(Clone)]
struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

async fn handler(State(reply): State<Reply>) -> Response<Body> {
    Response::builder()
        .status(reply.status)
        .header("content-type", reply.content_type)
        .body(Body::from(reply.body))
        .unwrap()
}

async fn spawn_server(reply: Reply) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().fallback(handler).with_state(reply);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), task)
}

#[derive(Clone)]
struct UpdateReply {
    probe: Vec<u8>,
    master: Vec<u8>,
}

async fn update_handler(State(reply): State<UpdateReply>, uri: axum::http::Uri) -> Response<Body> {
    if uri.path().ends_with("/internal/login-probe") {
        Response::builder()
            .header("content-type", "application/json")
            .body(Body::from(reply.probe))
            .unwrap()
    } else {
        Response::builder()
            .header("content-type", "application/octet-stream")
            .body(Body::from(reply.master))
            .unwrap()
    }
}

async fn spawn_update_server(reply: UpdateReply) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().fallback(update_handler).with_state(reply);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), task)
}

fn temp_dir() -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("haruki_master_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// A region's settings for these tests (after `tweak`), with the
/// account directory and the version file (`version_info`) in place.
fn test_config(api_url: &str, root: &Path, tweak: impl FnOnce(&mut ServerConfig)) -> ServerConfig {
    let mut config: ServerConfig = serde_yaml::from_str("{}").unwrap();
    config.api_url = api_url.to_string();
    config.nuverse_master_data_url = api_url.to_string();
    config.aes_key_hex = KEY.to_string();
    config.aes_iv_hex = IV.to_string();
    config.master_dir = root.join("master").to_string_lossy().into_owned();
    config.account_dir = root.join("accounts").to_string_lossy().into_owned();
    config.version_path = root.join("version.json").to_string_lossy().into_owned();
    config.prune_pending_path = root
        .join("prune-pending.json")
        .to_string_lossy()
        .into_owned();
    tweak(&mut config);
    std::fs::create_dir_all(&config.account_dir).unwrap();
    std::fs::write(
        &config.version_path,
        sonic_rs::to_string(&version_info()).unwrap(),
    )
    .unwrap();
    config
}

async fn make_client(
    region: ServerRegion,
    api_url: &str,
    root: &Path,
    tweak: impl FnOnce(&mut ServerConfig),
) -> Arc<SekaiClient> {
    Arc::new(
        SekaiClient::new(
            region,
            test_config(api_url, root, tweak),
            None,
            None,
            SekaiClient::build_http_client(None).unwrap(),
            None,
        )
        .await
        .unwrap(),
    )
}

/// The producer of `client`'s region on this node's own accounts.
fn local_updater(
    client: &Arc<SekaiClient>,
    asset_updaters: Vec<AssetUpdaterInfo>,
) -> MasterUpdater {
    MasterUpdater::new(
        client.context().clone(),
        Box::new(LocalAccounts::new(client.clone())),
        None,
        None,
        asset_updaters,
        None,
        crate::ingest_engine::DEFAULT_INGEST_CONCURRENCY,
    )
}

async fn make_updater(
    region: ServerRegion,
    api_url: &str,
    root: &Path,
    asset_updaters: Vec<AssetUpdaterInfo>,
) -> MasterUpdater {
    local_updater(
        &make_client(region, api_url, root, |_| {}).await,
        asset_updaters,
    )
}

async fn make_updater_with(
    region: ServerRegion,
    root: &Path,
    tweak: impl FnOnce(&mut ServerConfig),
) -> MasterUpdater {
    local_updater(
        &make_client(region, "http://127.0.0.1:1", root, tweak).await,
        Vec::new(),
    )
}

fn remote_source(region: ServerRegion, url: &str) -> RemoteMasterSource {
    RemoteMasterSource::new(
        region,
        &MasterRemoteSourceConfig {
            url: url.to_string(),
            token: "token".to_string(),
        },
        crate::upstream::build_internal_http_client().unwrap(),
    )
}

/// A remote-account producer as the scheduler builds it: a bare region
/// context (no client, no accounts) and the peer at `url`.
fn remote_updater(region: ServerRegion, url: &str, root: &Path) -> MasterUpdater {
    remote_updater_with(region, url, root, Vec::new())
}

fn remote_updater_with(
    region: ServerRegion,
    url: &str,
    root: &Path,
    asset_updaters: Vec<AssetUpdaterInfo>,
) -> MasterUpdater {
    let config = test_config(url, root, |_| {});
    let state = Arc::new(VersionState::for_server(region, &config));
    let ctx = RegionContext::new(
        region,
        config,
        SekaiClient::build_http_client(None).unwrap(),
        None,
        state,
    )
    .unwrap();
    MasterUpdater::new(
        Arc::new(ctx),
        Box::new(remote_source(region, url)),
        None,
        None,
        asset_updaters,
        None,
        crate::ingest_engine::DEFAULT_INGEST_CONCURRENCY,
    )
}

/// No splits to fetch (a Nuverse version, or a CP login without any).
struct NoSplits;

impl PayloadSource for NoSplits {
    fn fetch_split<'a>(
        &'a self,
        api_path: &'a str,
        _dest: &'a Path,
    ) -> futures::future::BoxFuture<'a, Result<u64, AppError>> {
        Box::pin(async move { Err(AppError::Internal(format!("unexpected split {api_path}"))) })
    }
}

fn cp_session() -> Arc<AccountSession> {
    Arc::new(AccountSession::new(crate::client::AccountType::CP(
        crate::client::SekaiAccountCP {
            user_id: "1".to_string(),
            device_id: "device".to_string(),
            credential: "credential".to_string(),
        },
    )))
}

fn version_info() -> VersionInfo {
    VersionInfo {
        app_version: "6.0.2".to_string(),
        app_hash: "app-hash".to_string(),
        data_version: "6.0.0.48".to_string(),
        asset_version: "6.0.0.1".to_string(),
        asset_hash: "stale-asset-hash".to_string(),
        cdn_version: 159,
    }
}

fn login_response() -> LoginResponse {
    LoginResponse {
        session_token: String::new(),
        data_version: String::new(),
        asset_version: String::new(),
        asset_hash: String::new(),
        suite_master_split_path: Vec::new(),
        cdn_version: 0,
        user_registration: None,
    }
}

/// #202: a CDN (Nuverse) dump is identified by its package (cdnVersion)
/// alone, so a dataVersion that moved on alone does not make the same
/// package a second dump; a CP dump keeps its data version.
#[test]
fn the_dump_key_identifies_the_payload() {
    use crate::client::protocol::MasterSource;
    let login = |data: &str, cdn: i32| LoginResponse {
        data_version: data.to_string(),
        cdn_version: cdn,
        ..login_response()
    };
    assert_eq!(
        dump_version(MasterSource::Cdn, &login("6.0.0.48", 159)),
        dump_version(MasterSource::Cdn, &login("6.0.0.49", 159)),
    );
    assert_eq!(
        dump_version(MasterSource::Cdn, &login("6.0.0.49", 159)).as_deref(),
        Some("/159")
    );
    assert_ne!(
        dump_version(MasterSource::Cdn, &login("6.0.0.49", 159)),
        dump_version(MasterSource::Cdn, &login("6.0.0.49", 160)),
    );
    assert_eq!(dump_version(MasterSource::Cdn, &login("6.0.0.49", 0)), None);
    // CP: unchanged format.
    assert_eq!(
        dump_version(MasterSource::ApiSplits, &login("6.0.0.49", 0)).as_deref(),
        Some("6.0.0.49/0")
    );
    assert_ne!(
        dump_version(MasterSource::ApiSplits, &login("6.0.0.48", 0)),
        dump_version(MasterSource::ApiSplits, &login("6.0.0.49", 0)),
    );
    assert_eq!(dump_version(MasterSource::ApiSplits, &login(" ", 0)), None);
}

#[test]
fn empty_nuverse_data_version_does_not_trigger_save() {
    assert_eq!(
        check_nuverse_versions(&login_response(), &version_info()),
        (false, false, false)
    );
}

#[test]
fn nuverse_cdn_update_does_not_send_empty_asset_version() {
    let mut login = login_response();
    login.cdn_version = 160;

    assert_eq!(
        check_nuverse_versions(&login, &version_info()),
        (true, false, true)
    );
}

#[test]
fn nuverse_empty_fields_preserve_versions_but_allow_empty_asset_hash() {
    let mut existing = serde_json::json!({
        "appVersion": "6.0.2",
        "appHash": "app-hash",
        "dataVersion": "6.0.0.48",
        "assetVersion": "6.0.0.1",
        "assetHash": "stale-asset-hash",
        "cdnVersion": 159
    })
    .as_object()
    .unwrap()
    .clone();
    let incoming = login_response();
    let merged = merge_version_state(
        ServerRegion::Cn,
        true,
        &mut existing,
        &VersionInfo {
            app_version: String::new(),
            app_hash: String::new(),
            data_version: incoming.data_version,
            asset_version: incoming.asset_version,
            asset_hash: incoming.asset_hash,
            cdn_version: incoming.cdn_version,
        },
    );

    assert_eq!(merged.app_version, "6.0.0");
    assert_eq!(merged.app_hash, "app-hash");
    assert_eq!(merged.data_version, "6.0.0.48");
    assert_eq!(merged.asset_version, "6.0.0.1");
    assert_eq!(merged.asset_hash, "");
    assert_eq!(merged.cdn_version, 159);
    assert_eq!(existing["assetHash"], "");
}

#[test]
fn cp_empty_asset_hash_preserves_existing_value() {
    let mut existing = serde_json::json!({"assetHash": "cp-asset-hash"})
        .as_object()
        .unwrap()
        .clone();
    let mut incoming = version_info();
    incoming.asset_hash.clear();

    let merged = merge_version_state(ServerRegion::Jp, false, &mut existing, &incoming);

    assert_eq!(merged.asset_hash, "cp-asset-hash");
}

#[test]
fn validates_safe_components_and_merge_fallbacks() {
    assert!(is_safe_path_component("master_001"));
    for invalid in ["", ".", "..", "a/b", "a\\b", "a\0b"] {
        assert!(!is_safe_path_component(invalid));
    }

    let mut existing = serde_json::Map::new();
    existing.insert("appVersion".to_string(), JsonValue::String(String::new()));
    existing.insert("cdnVersion".to_string(), JsonValue::from(-1));
    let merged = merge_version_state(ServerRegion::Jp, false, &mut existing, &version_info());
    assert_eq!(merged.app_version, "6.0.2");
    assert_eq!(merged.cdn_version, 159);
    assert_eq!(
        non_empty_or_existing("new", &existing, "dataVersion"),
        "new"
    );
    assert_eq!(
        existing_or_non_empty(&existing, "missing", "fallback"),
        "fallback"
    );
}

#[tokio::test]
async fn persisted_app_identity_follows_the_patch_pin() {
    let root = temp_dir();
    let path = root.join("version.json");
    let path = path.to_str().unwrap();
    std::fs::write(
        path,
        r#"{"appVersion":"6.4.0","appHash":"h","dataVersion":"1"}"#,
    )
    .unwrap();
    let app = AppIdentity {
        app_version: "6.4.1".to_string(),
        app_hash: "h".to_string(),
    };
    // Pinned (opt-in): 6.4.1 is stored as the 6.4.0 already there.
    assert!(!persist_app_identity(true, path, &app).await.unwrap());
    // Unpinned (the default): the patch release is kept, also through the
    // version merge.
    assert!(persist_app_identity(false, path, &app).await.unwrap());
    let merged = persist_version_file(ServerRegion::Cn, false, path, &version_info(), None)
        .await
        .unwrap();
    assert_eq!(merged.app_version, "6.4.1");
    let merged = persist_version_file(ServerRegion::Cn, true, path, &version_info(), None)
        .await
        .unwrap();
    assert_eq!(merged.app_version, "6.4.0");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn persists_versions_and_master_files_atomically() {
    let root = temp_dir();
    let updater = make_updater(ServerRegion::Jp, "http://127.0.0.1:1", &root, Vec::new()).await;
    let merged = updater
        .save_and_apply_version(&version_info())
        .await
        .unwrap();
    assert_eq!(merged.data_version, "6.0.0.48");
    assert!(root.join("6.0.0.48.json").exists());

    let master_dir = root.join("master");
    std::fs::create_dir_all(&master_dir).unwrap();
    let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
    let cipher = root.join("payload.bin");
    std::fs::write(
        &cipher,
        cryptor
            .pack(&serde_json::json!({"cards": [{"id": 1}], "musics": []}))
            .unwrap(),
    )
    .unwrap();
    let tables = updater
        .decode_master_payload(&cipher, master_dir.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(tables.len(), 2);
    assert!(master_dir.join("cards.json").exists());
    assert!(master_dir.join("musics.json").exists());
    assert!(
        std::fs::read_dir(&root).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".msgpack")),
        "no plaintext twin is staged"
    );
    std::fs::write(
        &cipher,
        cryptor.pack(&serde_json::json!({"../escape": []})).unwrap(),
    )
    .unwrap();
    assert!(updater
        .decode_master_payload(&cipher, master_dir.to_str().unwrap())
        .await
        .is_err());
    assert!(!root.join("escape.json").exists());

    let mut no_split = login_response();
    no_split.data_version = "6.0.0.49".to_string();
    updater
        .update_master_data(&NoSplits, &no_split)
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn computes_required_updates_and_publishes_version() {
    let root = temp_dir();
    let updater = make_updater(ServerRegion::Jp, "http://127.0.0.1:1", &root, Vec::new()).await;
    updater.ctx.version_state().reread().await.unwrap();
    let mut login = login_response();
    login.data_version = "6.0.0.49".to_string();
    login.asset_version = "broken".to_string();
    login.asset_hash = "new-hash".to_string();
    assert_eq!(
        updater.required_updates(&login, &version_info()),
        (true, true, true)
    );
    updater.log_master_update(&login, false);
    updater.log_master_update(&login, true);
    updater
        .save_publish_and_notify(version_info(), &login, None, true)
        .await
        .unwrap();
    assert_eq!(
        updater.ctx.version_state().current().data_version,
        "6.0.0.49"
    );
    {
        let headers = updater.ctx.version_state().headers();
        assert_eq!(headers.get("X-Data-Version").unwrap(), login.data_version);
        assert_eq!(headers.get("X-Asset-Version").unwrap(), login.asset_version);
    }
    updater.notify_sync_peers("6.0.0.49").await;
    updater.call_all_asset_updaters("asset", "hash", "").await;

    let nuverse = make_updater(ServerRegion::Cn, "http://127.0.0.1:1", &root, Vec::new()).await;
    assert_eq!(
        nuverse.required_updates(&login_response(), &version_info()),
        (false, false, false)
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn calls_asset_updater_for_success_failure_and_network_error() {
    for status in [204, 500] {
        let (url, server) = spawn_server(Reply {
            status,
            content_type: "application/json",
            body: Vec::new(),
        })
        .await;
        let root = temp_dir();
        let updater = make_updater(
            ServerRegion::Jp,
            "http://127.0.0.1:1",
            &root,
            vec![AssetUpdaterInfo {
                url,
                authorization: "token".to_string(),
                regions: Vec::new(),
            }],
        )
        .await;
        updater.call_all_asset_updaters("asset", "hash", "").await;
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    let root = temp_dir();
    let updater = make_updater(
        ServerRegion::Jp,
        "http://127.0.0.1:1",
        &root,
        vec![AssetUpdaterInfo {
            url: "http://127.0.0.1:1".to_string(),
            authorization: String::new(),
            regions: Vec::new(),
        }],
    )
    .await;
    updater.call_all_asset_updaters("asset", "hash", "").await;
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn asset_updater_payload_carries_the_login_app_version() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let seen = bodies.clone();
    let app = Router::new().fallback(move |body: axum::body::Bytes| {
        let seen = seen.clone();
        async move {
            seen.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            axum::http::StatusCode::ACCEPTED
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = temp_dir();
    let updater = make_updater(
        ServerRegion::Cn,
        "http://127.0.0.1:1",
        &root,
        vec![AssetUpdaterInfo {
            url: format!("http://{address}/v2/assets/update"),
            authorization: String::new(),
            regions: Vec::new(),
        }],
    )
    .await;

    updater
        .call_all_asset_updaters("asset", "hash", "6.5.0")
        .await;
    updater.call_all_asset_updaters("asset", "hash", "").await;
    {
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies[0]["region"], "cn");
        assert_eq!(bodies[0]["app_version"], "6.5.0");
        assert!(
            bodies[1].get("app_version").is_none(),
            "an unknown version is left out, not sent empty"
        );
    }

    let remote = |app_version: &str| AppIdentity {
        app_version: app_version.to_string(),
        app_hash: "hash".to_string(),
    };
    assert_eq!(updater.login_app_version(Some(&remote(" 6.5.1 "))), "6.5.1");
    assert_eq!(updater.login_app_version(Some(&remote(""))), "");
    updater
        .ctx
        .version_state()
        .apply(VersionEvent::FileReread(version_info()))
        .await
        .unwrap();
    assert_eq!(updater.login_app_version(None), "6.0.2");
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

async fn spawn_counting_server(
    status: u16,
    body: &'static str,
) -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    let app = Router::new().fallback(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), hits, task)
}

#[test]
fn asset_updater_regions_filter_and_deserialize() {
    let all: AssetUpdaterInfo = serde_yaml::from_str("url: http://a").unwrap();
    assert!(all.regions.is_empty());
    assert!(all.accepts(ServerRegion::Cn));
    let some: AssetUpdaterInfo =
        serde_yaml::from_str("url: http://a\nregions: [jp, en, cn]").unwrap();
    assert_eq!(
        some.regions,
        vec![ServerRegion::Jp, ServerRegion::En, ServerRegion::Cn]
    );
    assert!(some.accepts(ServerRegion::Cn));
    assert!(!some.accepts(ServerRegion::Tw));
    assert!(serde_yaml::from_str::<AssetUpdaterInfo>("url: x\nregions: [xx]").is_err());
}

#[test]
fn matches_only_region_disabled_conflicts() {
    assert!(is_region_disabled_conflict(
        r#"{"error":"region `cn` is disabled"}"#
    ));
    assert!(is_region_disabled_conflict("Region `tw` Is Disabled"));
    assert!(!is_region_disabled_conflict(
        r#"{"error":"an update job is already running"}"#
    ));
    assert!(!is_region_disabled_conflict(""));
}

#[tokio::test]
async fn skips_asset_updaters_for_other_regions_and_disabled_409() {
    let (jp_only, jp_hits, jp_task) = spawn_counting_server(204, "").await;
    let (disabled, disabled_hits, disabled_task) =
        spawn_counting_server(409, r#"{"error":"region `cn` is disabled"}"#).await;
    let (open, open_hits, open_task) = spawn_counting_server(200, "{}").await;
    let root = temp_dir();
    let updater = make_updater(
        ServerRegion::Cn,
        "http://127.0.0.1:1",
        &root,
        vec![
            AssetUpdaterInfo {
                url: jp_only,
                authorization: String::new(),
                regions: vec![ServerRegion::Jp],
            },
            AssetUpdaterInfo {
                url: disabled,
                authorization: String::new(),
                regions: Vec::new(),
            },
            AssetUpdaterInfo {
                url: open,
                authorization: String::new(),
                regions: vec![ServerRegion::Cn, ServerRegion::Tw],
            },
        ],
    )
    .await;
    // A retried 409 would sleep 60 s; the timeout proves it was not retried.
    tokio::time::timeout(
        Duration::from_secs(10),
        updater.call_all_asset_updaters("asset", "hash", ""),
    )
    .await
    .expect("disabled-region 409 must not be retried");
    assert_eq!(jp_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(disabled_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(open_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    jp_task.abort();
    disabled_task.abort();
    open_task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn retries_busy_409() {
    let (busy, hits, task) = spawn_counting_server(409, r#"{"error":"job already running"}"#).await;
    let root = temp_dir();
    let updater = make_updater(
        ServerRegion::Jp,
        "http://127.0.0.1:1",
        &root,
        vec![AssetUpdaterInfo {
            url: busy,
            authorization: String::new(),
            regions: Vec::new(),
        }],
    )
    .await;
    // A busy 409 goes into the 60 s retry sleep, so the call must still be pending.
    assert!(tokio::time::timeout(
        Duration::from_secs(2),
        updater.call_all_asset_updaters("asset", "hash", ""),
    )
    .await
    .is_err());
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

/// Every `haruki_sekai_asset_updater_calls_total` outcome label
/// (docs/metrics.md) is emitted for the case it names.
#[tokio::test]
async fn asset_updater_calls_are_counted_by_outcome() {
    use super::asset_updater::AssetUpdaterNotifier;
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let count = |outcome: &str| {
        capture.counter(
            names::ASSET_UPDATER_CALLS,
            &[("region", "jp"), ("outcome", outcome)],
        )
    };
    let entry = |url: &str| AssetUpdaterInfo {
        url: url.to_string(),
        authorization: String::new(),
        regions: Vec::new(),
    };
    let payload = |asset: &str| AssetUpdaterPayload::new(ServerRegion::Jp, asset, "hash", "");
    let (ok, _, ok_task) = spawn_counting_server(204, "").await;
    let (failing, _, failing_task) = spawn_counting_server(500, "").await;
    let (disabled, _, disabled_task) =
        spawn_counting_server(409, r#"{"error":"region `jp` is disabled"}"#).await;
    let (busy, busy_hits, busy_task) =
        spawn_counting_server(409, r#"{"error":"job already running"}"#).await;

    let notifier = Arc::new(
        AssetUpdaterNotifier::new(
            ServerRegion::Jp,
            vec![
                entry(&ok),
                entry(&failing),
                entry(&disabled),
                entry(&busy),
                entry("http://127.0.0.1:1"),
            ],
            reqwest::Client::new(),
        )
        .with_conflict_retry_delay(Duration::ZERO),
    );
    tokio::time::timeout(Duration::from_secs(30), notifier.call_all(&payload("a1")))
        .await
        .expect("no retry waits");
    assert_eq!(count("ok"), 1);
    assert_eq!(count("error_status"), 1);
    assert_eq!(count("disabled"), 1);
    assert_eq!(count("busy_gave_up"), 1);
    assert_eq!(count("network_error"), 1);
    assert_eq!(
        busy_hits.load(std::sync::atomic::Ordering::SeqCst),
        11,
        "the first call and ten retries"
    );

    // Background calls: one busy updater that keeps them running.
    let background = Arc::new(AssetUpdaterNotifier::new(
        ServerRegion::Jp,
        vec![entry(&busy)],
        reqwest::Client::new(),
    ));
    background.notify(payload("a2"));
    assert!(background.is_running());
    background.notify(payload("a2"));
    assert_eq!(count("already_running"), 1);
    assert_eq!(count("superseded"), 0);
    background.notify(payload("a3"));
    assert_eq!(count("superseded"), 1);
    assert_eq!(count("already_running"), 1);
    assert!(background.is_running());

    for task in [ok_task, failing_task, disabled_task, busy_task] {
        task.abort();
    }
}

#[tokio::test]
async fn remote_source_probes_and_fetches_streams() {
    let probe = LoginProbeResponse {
        ok: true,
        kind: None,
        message: None,
        data_version: "data".to_string(),
        asset_version: "asset".to_string(),
        asset_hash: "hash".to_string(),
        cdn_version: 7,
        suite_master_split_path: vec!["split".to_string()],
        app_version: String::new(),
        app_hash: String::new(),
    };
    let (url, server) = spawn_server(Reply {
        status: 200,
        content_type: "application/json",
        body: serde_json::to_vec(&probe).unwrap(),
    })
    .await;
    let source = RemoteMasterSource::new(
        ServerRegion::Jp,
        &MasterRemoteSourceConfig {
            url,
            token: "token".to_string(),
        },
        crate::upstream::build_internal_http_client().unwrap(),
    );
    let probed = source.probe().await.unwrap();
    assert_eq!(probed.login.data_version, "data");
    assert_eq!(probed.app, AppIdentity::default());
    server.abort();

    let (url, server) = spawn_server(Reply {
        status: 200,
        content_type: "application/octet-stream",
        body: vec![1, 2, 3],
    })
    .await;
    let source = RemoteMasterSource::new(
        ServerRegion::Jp,
        &MasterRemoteSourceConfig {
            url,
            token: String::new(),
        },
        crate::upstream::build_internal_http_client().unwrap(),
    );
    let dest = std::env::temp_dir().join(format!("haruki_split_{}", uuid::Uuid::new_v4()));
    assert_eq!(
        source.fetch_split_to_file("/split", &dest).await.unwrap(),
        3
    );
    assert_eq!(std::fs::read(&dest).unwrap(), vec![1, 2, 3]);
    server.abort();

    let envelope = InternalApiResponse {
        ok: false,
        status: Some(403),
        data: None,
        kind: Some("session_error".to_string()),
        message: Some("expired".to_string()),
    };
    let (url, server) = spawn_server(Reply {
        status: 200,
        content_type: "application/json",
        body: serde_json::to_vec(&envelope).unwrap(),
    })
    .await;
    let source = RemoteMasterSource::new(
        ServerRegion::Jp,
        &MasterRemoteSourceConfig {
            url,
            token: String::new(),
        },
        crate::upstream::build_internal_http_client().unwrap(),
    );
    assert!(matches!(
        source.fetch_split_to_file("/split", &dest).await,
        Err(AppError::SessionError)
    ));
    server.abort();

    let (url, server) = spawn_server(Reply {
        status: 500,
        content_type: "text/plain",
        body: Vec::new(),
    })
    .await;
    let source = RemoteMasterSource::new(
        ServerRegion::Jp,
        &MasterRemoteSourceConfig {
            url,
            token: String::new(),
        },
        crate::upstream::build_internal_http_client().unwrap(),
    );
    assert!(matches!(
        source.fetch_split_to_file("/split", &dest).await,
        Err(AppError::NetworkError(_))
    ));
    server.abort();
    let _ = std::fs::remove_file(&dest);
}

/// How a game-stream relay answer is read: a JSON content type (any
/// parameters) is an error envelope; otherwise the bytes are the game's
/// body and `x-haruki-game-status` says what the game answered (absent or
/// unparsable = 200, from relays older than the header).
#[tokio::test]
async fn game_stream_reply_is_classified_by_content_type_and_game_status() {
    use axum::http::HeaderValue;
    let envelope = serde_json::to_vec(&InternalApiResponse {
        ok: false,
        status: None,
        data: None,
        kind: Some("upgrade_required".to_string()),
        message: Some("Upgrade required".to_string()),
    })
    .unwrap();
    // (content type, x-haruki-game-status, body, bytes written or error)
    type Case = (
        &'static str,
        Option<&'static str>,
        Vec<u8>,
        Result<u64, &'static str>,
    );
    let cases: Vec<Case> = vec![
        ("application/octet-stream", Some("200"), vec![9, 9], Ok(2)),
        ("application/octet-stream", None, vec![1, 2, 3], Ok(3)),
        ("application/octet-stream", Some("garbage"), vec![7], Ok(1)),
        (
            "application/octet-stream",
            Some("403"),
            vec![1],
            Err("unknown:403"),
        ),
        (
            "application/octet-stream",
            Some("426"),
            vec![1],
            Err("unknown:426"),
        ),
        (
            "application/json",
            None,
            envelope.clone(),
            Err("upgrade_required"),
        ),
        (
            "application/json; charset=utf-8",
            Some("200"),
            envelope.clone(),
            Err("upgrade_required"),
        ),
    ];
    for (content_type, game_status, body, expected) in cases {
        let app = Router::new().fallback(move || {
            let body = body.clone();
            async move {
                let mut response = Response::new(Body::from(body));
                let headers = response.headers_mut();
                headers.insert("content-type", HeaderValue::from_static(content_type));
                if let Some(status) = game_status {
                    headers.insert("x-haruki-game-status", HeaderValue::from_static(status));
                }
                response
            }
        });
        let url = crate::test_support::serve(app).await;
        let source = RemoteMasterSource::new(
            ServerRegion::Jp,
            &MasterRemoteSourceConfig {
                url,
                token: String::new(),
            },
            crate::upstream::build_internal_http_client().unwrap(),
        );
        let dest = std::env::temp_dir().join(format!("haruki_split_{}", uuid::Uuid::new_v4()));
        let outcome = source.fetch_split_to_file("/split", &dest).await;
        let label = format!("{content_type} {game_status:?}");
        match (outcome, expected) {
            (Ok(bytes), Ok(expected)) => assert_eq!(bytes, expected, "{label}"),
            (Err(AppError::Unknown { status, .. }), Err(expected)) => {
                assert_eq!(format!("unknown:{status}"), expected, "{label}");
                assert!(!dest.exists(), "{label}: a non-200 body is never written");
            }
            (Err(e), Err(expected)) => assert_eq!(e.kind(), expected, "{label}"),
            (outcome, expected) => panic!("{label}: {outcome:?} vs {expected:?}"),
        }
        let _ = std::fs::remove_file(&dest);
    }
}

/// One master payload is decoded at a time per process: a decode waits
/// for the single `DECODE_GATE` permit, so the peaks of several regions'
/// decodes never stack.
#[tokio::test]
async fn master_decodes_wait_for_the_single_decode_permit() {
    let root = temp_dir();
    let updater =
        Arc::new(make_updater(ServerRegion::Jp, "http://127.0.0.1:1", &root, vec![]).await);
    let cipher = root.join("payload.bin");
    std::fs::write(
        &cipher,
        sekai_crypto::SekaiCryptor::from_hex(KEY, IV)
            .unwrap()
            .pack(&serde_json::json!({"cards": [{"id": 1}]}))
            .unwrap(),
    )
    .unwrap();
    let master_dir = root.join("master").to_string_lossy().into_owned();
    std::fs::create_dir_all(&master_dir).unwrap();
    // Held here (waiting out any other test's decode first).
    let permit = DECODE_GATE.acquire().await.unwrap();
    assert!(
        DECODE_GATE.try_acquire().is_err(),
        "the gate has one permit"
    );
    let task = {
        let (updater, cipher, master_dir) = (updater.clone(), cipher.clone(), master_dir.clone());
        tokio::spawn(async move { updater.decode_master_payload(&cipher, &master_dir).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !task.is_finished(),
        "a decode started while another held the gate"
    );
    assert!(!root.join("master/cards.json").exists());
    drop(permit);
    let produced = task.await.unwrap().unwrap();
    assert!(produced.contains("cards.json"));
    assert!(root.join("master/cards.json").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn restores_master_with_separate_cipher_and_rejects_partial_override() {
    let root = temp_dir();
    let updater = make_updater_with(ServerRegion::Tw, &root, |config| {
        config.master_aes_key_hex = IV.to_string();
        config.master_aes_iv_hex = KEY.to_string();
    })
    .await;
    let master_cipher = sekai_crypto::SekaiCryptor::from_hex(IV, KEY).unwrap();
    let body = master_cipher
        .pack(&serde_json::json!({"cards": [{"id": 640}]}))
        .unwrap();
    assert!(updater
        .ctx
        .cryptor()
        .unpack::<serde_json::Value>(&body)
        .is_err());
    let cipher = root.join("master.bin");
    std::fs::write(&cipher, body).unwrap();
    let master = root.join("master");
    std::fs::create_dir_all(&master).unwrap();
    updater
        .decode_master_payload(&cipher, master.to_str().unwrap())
        .await
        .unwrap();
    let cards: serde_json::Value =
        serde_json::from_slice(&std::fs::read(master.join("cards.json")).unwrap()).unwrap();
    assert_eq!(cards[0]["id"], 640);
    let partial = make_updater_with(ServerRegion::Tw, &root, |config| {
        config.master_aes_key_hex = IV.to_string();
    })
    .await;
    assert!(matches!(
        partial
            .decode_master_payload(&cipher, master.to_str().unwrap())
            .await,
        Err(AppError::CryptoError(_))
    ));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn downloads_and_restores_nuverse_master() {
    let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
    let body = cryptor
        .pack(&serde_json::json!({"cards": [{"id": 1}]}))
        .unwrap();
    let (url, server) = spawn_server(Reply {
        status: 200,
        content_type: "application/octet-stream",
        body,
    })
    .await;
    let root = temp_dir();
    let updater = make_updater(ServerRegion::Cn, &url, &root, Vec::new()).await;
    let cipher = root.join("nuverse.bin");
    let len = updater
        .download_nuverse_master(&url, &cipher)
        .await
        .unwrap();
    assert_eq!(
        len as usize,
        std::fs::metadata(&cipher).unwrap().len() as usize
    );
    let master_dir = root.join("master");
    std::fs::create_dir_all(&master_dir).unwrap();
    updater
        .decode_master_payload(&cipher, master_dir.to_str().unwrap())
        .await
        .unwrap();
    let cards: serde_json::Value =
        sonic_rs::from_slice(&std::fs::read(master_dir.join("cards.json")).unwrap()).unwrap();
    assert_eq!(cards[0]["id"], 1);
    std::fs::remove_file(master_dir.join("cards.json")).unwrap();
    let mut login = login_response();
    login.cdn_version = 1;
    updater.update_master_data(&NoSplits, &login).await.unwrap();
    assert!(root.join("master/cards.json").exists());
    server.abort();
    // A failing download surfaces the last transport error.
    let dead = make_updater(ServerRegion::Cn, "http://127.0.0.1:1", &root, Vec::new()).await;
    assert!(dead
        .download_nuverse_master("http://127.0.0.1:1/x", &cipher)
        .await
        .is_err());
    std::fs::remove_dir_all(root).unwrap();
}

/// The Nuverse master download as the CDN sees it (method, path, headers;
/// `test_support::describe_request`). It goes through the region's default
/// HTTP client, not the game transport: no identity, session or configured
/// game headers. A change here is a change to what the CDN sees. (The CP
/// master split is pinned with the CP client's golden transcript,
/// `client::sekai_client::tests::protocol_wire`.)
const NUVERSE_MASTER_TRANSCRIPT: &str = "GET /master-data-160.info
  accept-encoding: zstd,gzip,br
  accept: */*
  body: -";

#[tokio::test]
async fn the_nuverse_master_download_matches_the_golden_transcript() {
    let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
    let body = cryptor
        .pack(&serde_json::json!({"cards": [{"id": 1}]}))
        .unwrap();
    let transcript = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let app = Router::new().fallback({
        let transcript = transcript.clone();
        move |method: axum::http::Method,
              uri: axum::http::Uri,
              headers: axum::http::HeaderMap,
              request: axum::body::Bytes| {
            let transcript = transcript.clone();
            let body = body.clone();
            async move {
                transcript
                    .lock()
                    .push(crate::test_support::describe_request(
                        &method, &uri, &headers, &request,
                    ));
                Response::builder()
                    .header("content-type", "application/octet-stream")
                    .body(Body::from(body))
                    .unwrap()
            }
        }
    });
    let url = crate::test_support::serve(app).await;
    let root = temp_dir();
    let updater = make_updater_with(ServerRegion::Tw, &root, |config| {
        config.nuverse_master_data_url = url.clone();
        config
            .headers
            .insert("X-Game-Only".to_string(), "never on the CDN".to_string());
    })
    .await;
    let mut login = login_response();
    login.cdn_version = 160;
    updater.update_master_data(&NoSplits, &login).await.unwrap();
    assert!(root.join("master/cards.json").exists());
    assert_eq!(transcript.lock().join("\n\n"), NUVERSE_MASTER_TRANSCRIPT);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_nuverse_master_restores_with_the_bundle_of_its_own_data_version() {
    use crate::test_support::{restored_field, write_schema_set};
    let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
    let body = cryptor.pack(&serde_json::json!({"things": [[1]]})).unwrap();
    let (url, server) = spawn_server(Reply {
        status: 200,
        content_type: "application/octet-stream",
        body,
    })
    .await;
    let root = temp_dir();
    let sets = root.join("structures");
    write_schema_set(&sets, "6.0.0", "6.0.0", "cn", "old");
    write_schema_set(&sets, "6.4.0", "6.4.0", "cn", "new");
    // The version file says 6.0.0.48: the region starts on the 6.0 set.
    let config = test_config(&url, &root, |config| {
        config.nuverse_schema_bundles_dir = sets.to_string_lossy().into_owned();
    });
    let schema = crate::client::RegionSchema::open(ServerRegion::Cn, &config).unwrap();
    let client = Arc::new(
        SekaiClient::new(
            ServerRegion::Cn,
            config,
            None,
            None,
            SekaiClient::build_http_client(None).unwrap(),
            schema,
        )
        .await
        .unwrap(),
    );
    assert_eq!(restored_field(&client.context().schema().unwrap()), "old");
    let updater = local_updater(&client, Vec::new());
    // The login announces 6.4 data: it is decoded with the 6.4 set.
    let mut login = login_response();
    login.cdn_version = 1;
    login.data_version = "6.4.0.1".to_string();
    updater.update_master_data(&NoSplits, &login).await.unwrap();
    let things: serde_json::Value =
        sonic_rs::from_slice(&std::fs::read(root.join("master/things.json")).unwrap()).unwrap();
    assert_eq!(things, serde_json::json!([{"new": 1}]));
    // The region's own choice follows the version it sends, not the producer.
    assert_eq!(restored_field(&client.context().schema().unwrap()), "old");
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn downloads_cp_splits_locally_and_through_remote_source() {
    let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
    let encrypted = cryptor
        .pack(&serde_json::json!({"events": [{"id": 1}]}))
        .unwrap();
    let (url, server) = spawn_server(Reply {
        status: 200,
        content_type: "application/octet-stream",
        body: encrypted.clone(),
    })
    .await;
    let root = temp_dir();
    let client = make_client(ServerRegion::Jp, &url, &root, |_| {}).await;
    let updater = local_updater(&client, Vec::new());
    let splits = SessionSplits::new(&client, cp_session());
    let cipher = root.join("split.bin");
    splits.fetch_split("/split", &cipher).await.unwrap();
    assert_eq!(std::fs::read(&cipher).unwrap(), encrypted);
    let mut login = login_response();
    login.suite_master_split_path = vec!["split".to_string(), "/split".to_string()];
    std::fs::create_dir_all(root.join("master")).unwrap();
    updater
        .download_master_files(&splits, &login, root.join("master").to_str().unwrap())
        .await
        .unwrap();
    assert!(root.join("master/events.json").exists());
    server.abort();

    let (url, server) = spawn_server(Reply {
        status: 200,
        content_type: "application/octet-stream",
        body: encrypted.clone(),
    })
    .await;
    let remote = remote_source(ServerRegion::Jp, &url);
    remote.fetch_split("/split", &cipher).await.unwrap();
    assert_eq!(std::fs::read(&cipher).unwrap(), encrypted);
    let master_dir = root.join("master");
    std::fs::remove_file(master_dir.join("events.json")).unwrap();
    updater
        .decode_master_payload(&cipher, master_dir.to_str().unwrap())
        .await
        .unwrap();
    let events: serde_json::Value =
        sonic_rs::from_slice(&std::fs::read(master_dir.join("events.json")).unwrap()).unwrap();
    assert_eq!(events[0]["id"], 1);
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

async fn path_handler(
    State(bodies): State<Arc<std::collections::HashMap<String, Vec<u8>>>>,
    uri: axum::http::Uri,
) -> Response<Body> {
    let split = uri.path().rsplit('/').next().unwrap_or_default();
    let body = bodies.get(split).cloned().unwrap_or_default();
    Response::builder()
        .header("content-type", "application/octet-stream")
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn prunes_stale_files_only_after_a_complete_dump() {
    let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
    let bodies: std::collections::HashMap<String, Vec<u8>> = [
        (
            "a".to_string(),
            cryptor
                .pack(&serde_json::json!({"a": [{"id": 1}], "b": []}))
                .unwrap(),
        ),
        (
            "b".to_string(),
            cryptor
                .pack(&serde_json::json!({"c": [], "d": {"k": 1}}))
                .unwrap(),
        ),
        ("bad".to_string(), b"not a master payload".to_vec()),
    ]
    .into_iter()
    .collect();
    let app = Router::new()
        .fallback(path_handler)
        .with_state(Arc::new(bodies));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let root = temp_dir();
    let client = make_client(ServerRegion::Jp, &url, &root, |_| {}).await;
    let updater = local_updater(&client, Vec::new());
    let splits = SessionSplits::new(&client, cp_session());
    let master = root.join("master");
    std::fs::create_dir_all(&master).unwrap();
    std::fs::write(master.join("dropped.json"), "[]").unwrap();
    std::fs::write(master.join("notes.txt"), "keep").unwrap();
    let login = |splits: &[&str]| {
        let mut login = login_response();
        login.suite_master_split_path = splits.iter().map(|s| s.to_string()).collect();
        login
    };

    // A failed split aborts the update before any pruning (or pending).
    assert!(updater
        .update_master_data(&splits, &login(&["/a", "/bad"]))
        .await
        .is_err());
    assert!(!root.join("prune-pending.json").exists());

    // First complete dump over two splits: the union is kept and the
    // missing table only becomes pending.
    updater
        .update_master_data(&splits, &login(&["/a", "b"]))
        .await
        .unwrap();
    assert!(master.join("dropped.json").exists());
    assert!(root.join("prune-pending.json").exists());
    // Missing again from the next complete dump: deleted.
    updater
        .update_master_data(&splits, &login(&["/a", "b"]))
        .await
        .unwrap();
    for name in ["a.json", "b.json", "c.json", "d.json", "notes.txt"] {
        assert!(master.join(name).exists(), "{name} kept");
    }
    assert!(!master.join("dropped.json").exists());
    std::fs::write(master.join("dropped.json"), "[]").unwrap();

    // A dump far smaller than the directory trips the guard: the update
    // succeeds but nothing is deleted.
    updater
        .update_master_data(&splits, &login(&["/a"]))
        .await
        .unwrap();
    for name in ["a.json", "b.json", "c.json", "d.json", "dropped.json"] {
        assert!(master.join(name).exists(), "{name} kept by the guard");
    }
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn notifies_successful_and_failing_sync_peers() {
    for status in [200, 500] {
        let (url, server) = spawn_server(Reply {
            status,
            content_type: "application/json",
            body: Vec::new(),
        })
        .await;
        let root = temp_dir();
        let updater = make_updater_with(ServerRegion::Jp, &root, |config| {
            config
                .master_sync
                .notify
                .push(crate::config::MasterSyncPeer {
                    url,
                    token: "secret".to_string(),
                });
        })
        .await;
        updater.notify_sync_peers("data").await;
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn remote_source_reports_bad_status_and_error_probe() {
    for (status, body) in [
        (500, Vec::new()),
        (
            200,
            serde_json::to_vec(&LoginProbeResponse {
                ok: false,
                kind: Some("no_account".to_string()),
                message: Some("none".to_string()),
                data_version: String::new(),
                asset_version: String::new(),
                asset_hash: String::new(),
                cdn_version: 0,
                suite_master_split_path: Vec::new(),
                app_version: String::new(),
                app_hash: String::new(),
            })
            .unwrap(),
        ),
    ] {
        let (url, server) = spawn_server(Reply {
            status,
            content_type: "application/json",
            body,
        })
        .await;
        let source = RemoteMasterSource::new(
            ServerRegion::Jp,
            &MasterRemoteSourceConfig {
                url,
                token: String::new(),
            },
            crate::upstream::build_internal_http_client().unwrap(),
        );
        assert!(source.probe().await.is_err());
        server.abort();
    }
}

#[tokio::test]
async fn check_update_runs_complete_remote_nuverse_pipeline() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    // The local version file says 6.0.2 / app-hash (`version_info`).
    for (remote_version, expected_version, expected_hash) in [
        // A newer account node identity is adopted.
        ("6.1.0", "6.1.0", "remote-app-hash"),
        // A stale account node (not pushed to yet) never rolls back.
        ("6.0.1", "6.0.2", "app-hash"),
        // The same version with another hash is the account node's.
        ("6.0.2", "6.0.2", "remote-app-hash"),
    ] {
        let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
        let probe = LoginProbeResponse {
            ok: true,
            kind: None,
            message: None,
            data_version: "6.0.0.49".to_string(),
            asset_version: "6.0.0.2".to_string(),
            asset_hash: "new-asset".to_string(),
            cdn_version: 160,
            suite_master_split_path: Vec::new(),
            app_version: remote_version.to_string(),
            app_hash: "remote-app-hash".to_string(),
        };
        let (url, server) = spawn_update_server(UpdateReply {
            probe: serde_json::to_vec(&probe).unwrap(),
            master: cryptor
                .pack(&serde_json::json!({"cards": [{"id": 1}]}))
                .unwrap(),
        })
        .await;
        let root = temp_dir();
        // As the scheduler builds it: no client for the region.
        let updater = remote_updater(ServerRegion::Cn, &url, &root);
        updater.ctx.version_state().reread().await.unwrap();
        updater.check_update().await;
        assert!(root.join("master/cards.json").exists());
        let cn = ("region", "cn");
        assert_eq!(
            capture.gauge(names::MASTER_LAST_RESULT, &[cn, ("result", "ok")]),
            Some(1.0)
        );
        assert_eq!(
            capture.gauge(
                names::MASTER_DATA_VERSION,
                &[cn, ("data_version", "6.0.0.49")]
            ),
            Some(1.0)
        );
        assert!(capture.counter(names::MASTER_DOWNLOAD_BYTES, &[cn]) > 0);
        let persisted: VersionInfo =
            sonic_rs::from_slice(&std::fs::read(root.join("version.json")).unwrap()).unwrap();
        assert_eq!(persisted.data_version, "6.0.0.49");
        assert_eq!(persisted.cdn_version, 160);
        assert_eq!(persisted.app_version, expected_version, "{remote_version}");
        assert_eq!(persisted.app_hash, expected_hash, "{remote_version}");
        // The region's identity follows what the file now says.
        let state = updater.ctx.version_state();
        let headers = state.headers();
        assert_eq!(headers.get("X-App-Version").unwrap(), expected_version);
        assert_eq!(headers.get("X-App-Hash").unwrap(), expected_hash);
        assert_eq!(state.current().app_version, expected_version);
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn version_backoff_doubles_to_a_cap_and_resets_on_success_or_a_new_version() {
    let key = |data: &str| VersionKey {
        data_version: data.to_string(),
        asset_version: "6.0.0.2".to_string(),
        asset_hash: String::new(),
        cdn_version: 160,
    };
    let t0 = std::time::Instant::now();
    let secs = |s: u64| Duration::from_secs(s);
    let mut backoff = VersionBackoff::default();
    assert!(backoff.holds(&key("1"), t0).is_none());
    let waits: Vec<u64> = (0..8)
        .map(|_| backoff.failed(&key("1"), t0).as_secs() / 60)
        .collect();
    assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30, 30]);

    let mut backoff = VersionBackoff::default();
    assert_eq!(backoff.failed(&key("1"), t0), secs(60));
    assert_eq!(backoff.holds(&key("1"), t0 + secs(10)), Some((1, secs(50))));
    // The next minute's tick runs it, even when it fires a little early.
    assert!(backoff.holds(&key("1"), t0 + secs(57)).is_none());
    assert_eq!(backoff.failed(&key("1"), t0), secs(120));
    // Another version is produced at once and starts its own count.
    assert!(backoff.holds(&key("2"), t0 + secs(1)).is_none());
    assert_eq!(backoff.failed(&key("1"), t0), secs(60));
    backoff.succeeded();
    assert!(backoff.holds(&key("1"), t0 + secs(1)).is_none());
    assert_eq!(backoff.failed(&key("1"), t0), secs(60));
}

/// A version whose payload does not decode is downloaded once per
/// backoff step, not on every minute's check; the check itself (the
/// login probe) still runs every time.
#[tokio::test]
async fn a_failing_version_is_held_back_between_attempts() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let probe = LoginProbeResponse {
        ok: true,
        kind: None,
        message: None,
        data_version: "6.0.0.49".to_string(),
        asset_version: "6.0.0.2".to_string(),
        asset_hash: "new-asset".to_string(),
        cdn_version: 160,
        suite_master_split_path: Vec::new(),
        app_version: String::new(),
        app_hash: String::new(),
    };
    let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let downloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new().fallback({
        let probes = probes.clone();
        let downloads = downloads.clone();
        let probe = serde_json::to_vec(&probe).unwrap();
        move |uri: axum::http::Uri| {
            let probes = probes.clone();
            let downloads = downloads.clone();
            let probe = probe.clone();
            async move {
                let counter = if uri.path().ends_with("/internal/login-probe") {
                    &probes
                } else {
                    &downloads
                };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (content_type, body) = if uri.path().ends_with("/internal/login-probe") {
                    ("application/json", probe)
                } else {
                    ("application/octet-stream", b"not a master payload".to_vec())
                };
                Response::builder()
                    .header("content-type", content_type)
                    .body(Body::from(body))
                    .unwrap()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = temp_dir();
    let updater = remote_updater(ServerRegion::Cn, &url, &root);
    let count = |c: &std::sync::atomic::AtomicUsize| c.load(std::sync::atomic::Ordering::SeqCst);
    let cn = ("region", "cn");
    let last = |result: &str| capture.gauge(names::MASTER_LAST_RESULT, &[cn, ("result", result)]);

    updater.check_update().await;
    assert_eq!((count(&probes), count(&downloads)), (1, 1));
    assert_eq!(last("failed"), Some(1.0));
    for _ in 0..3 {
        updater.check_update().await;
    }
    assert_eq!((count(&probes), count(&downloads)), (4, 1));
    assert_eq!(last("backoff"), Some(1.0));
    assert_eq!(
        capture.counter(names::MASTER_RUNS, &[cn, ("result", "backoff")]),
        3
    );
    // Due again: one more attempt, then held back for twice as long.
    updater.backoff.lock().expire();
    updater.check_update().await;
    assert_eq!((count(&probes), count(&downloads)), (5, 2));
    assert_eq!(updater.backoff.lock().state.as_ref().unwrap().failures, 2);
    updater.check_update().await;
    assert_eq!(count(&downloads), 2);
    let persisted: VersionInfo =
        sonic_rs::from_slice(&std::fs::read(root.join("version.json")).unwrap()).unwrap();
    assert_eq!(persisted.data_version, "6.0.0.48", "nothing was saved");
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn peer_app_identity_is_adopted_forward_only() {
    let id = |version: &str, hash: &str| AppIdentity {
        app_version: version.to_string(),
        app_hash: hash.to_string(),
    };
    let local = id("6.5.0", "h");
    let cases = [
        (id("6.6.0", "h2"), AdoptDecision::Adopt),
        (id("6.5.0.1", "h2"), AdoptDecision::Adopt),
        (id("6.10.0", "h"), AdoptDecision::Adopt),
        (id("6.5.0", "h2"), AdoptDecision::Adopt),
        (id(" 6.5.0 ", "h"), AdoptDecision::Unchanged),
        (id("6.5", "h"), AdoptDecision::Unchanged),
        (id("6.5.0", ""), AdoptDecision::Unchanged),
        (id("", ""), AdoptDecision::Unchanged),
        (id("6.4.9", "h2"), AdoptDecision::Older),
        (id("6.4.99.9", "h"), AdoptDecision::Older),
        (id("6.6.x", "h2"), AdoptDecision::Incomparable),
        (id("", "h2"), AdoptDecision::Incomparable),
    ];
    for (incoming, expected) in cases {
        assert_eq!(adopt_decision(&local, &incoming), expected, "{incoming:?}");
    }
    // Nothing recorded locally: anything fills the gap.
    assert_eq!(
        adopt_decision(&id("", ""), &id("6.0.0", "h")),
        AdoptDecision::Adopt
    );
    assert_eq!(
        adopt_decision(&id("6.0.0", ""), &id("", "h")),
        AdoptDecision::Adopt
    );
    assert_eq!(
        adopt_decision(&id("bad", "h"), &id("6.0.0", "h")),
        AdoptDecision::Incomparable
    );
}

#[tokio::test]
async fn adopting_a_peer_identity_never_downgrades_the_file() {
    let root = temp_dir();
    let path = root.join("version.json");
    let path = path.to_str().unwrap();
    std::fs::write(
        path,
        r#"{"appVersion":"6.5.0","appHash":"h","dataVersion":"1","assetVersion":"1"}"#,
    )
    .unwrap();
    let read = || -> VersionInfo { sonic_rs::from_slice(&std::fs::read(path).unwrap()).unwrap() };
    let app = |version: &str, hash: &str| AppIdentity {
        app_version: version.to_string(),
        app_hash: hash.to_string(),
    };
    let adopt = |incoming: AppIdentity| async move {
        adopt_peer_app_identity(ServerRegion::Tw, false, path, &incoming, "owner")
            .await
            .unwrap()
    };
    assert!(!adopt(app("6.4.0", "old")).await);
    assert_eq!(read().app_version, "6.5.0");
    assert_eq!(read().app_hash, "h");
    assert!(adopt(app("6.6.0", "new")).await);
    assert_eq!(read().app_version, "6.6.0");
    assert_eq!(read().app_hash, "new");
    assert!(!adopt(app("6.6.0", "new")).await);
    assert_eq!(read().data_version, "1");
    // The patch pin applies before the comparison: 6.6.3 pins to 6.6.0.
    assert!(
        !adopt_peer_app_identity(ServerRegion::Tw, true, path, &app("6.6.3", "new"), "owner")
            .await
            .unwrap()
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn version_merge_keeps_the_on_disk_app_identity() {
    // A master update or sync never moves appVersion/appHash: they belong
    // to the app-identity push (unless the file has none yet).
    let mut existing = serde_json::json!({
        "appVersion": "6.5.0",
        "appHash": "pushed-hash",
        "dataVersion": "6.5.0.1",
    })
    .as_object()
    .unwrap()
    .clone();
    let incoming = VersionInfo {
        app_version: "6.5.2".to_string(),
        app_hash: "other-hash".to_string(),
        data_version: "6.5.0.2".to_string(),
        ..version_info()
    };
    let merged = merge_version_state(ServerRegion::Tw, false, &mut existing, &incoming);
    assert_eq!(merged.app_version, "6.5.0");
    assert_eq!(merged.app_hash, "pushed-hash");
    assert_eq!(merged.data_version, "6.5.0.2");
    assert_eq!(existing["appVersion"], "6.5.0");
    assert_eq!(existing["appHash"], "pushed-hash");
}

/// A producer on this node's own accounts: the version check logs in
/// through `LocalAccounts` (`probe_login`), and the version's splits are
/// downloaded with the session that check used.
#[tokio::test]
async fn check_update_runs_the_local_cp_pipeline_on_the_checked_session() {
    let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
    let login = cryptor
        .pack(&serde_json::json!({
            "sessionToken": "checked-session",
            "dataVersion": "6.0.0.49",
            "assetVersion": "6.0.0.1",
            "assetHash": "stale-asset-hash",
            "suiteMasterSplitPath": ["suite/master/1"],
        }))
        .unwrap();
    let master = cryptor
        .pack(&serde_json::json!({"cards": [{"id": 1}]}))
        .unwrap();
    let logins = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let split_tokens = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let app = Router::new().fallback({
        let (logins, split_tokens) = (logins.clone(), split_tokens.clone());
        move |method: axum::http::Method, uri: axum::http::Uri, headers: axum::http::HeaderMap| {
            let (logins, split_tokens) = (logins.clone(), split_tokens.clone());
            let (login, master) = (login.clone(), master.clone());
            async move {
                let body = if method == axum::http::Method::PUT && uri.path() == "/api/user/1/auth"
                {
                    logins.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    login
                } else {
                    assert_eq!(uri.path(), "/api/suite/master/1");
                    split_tokens
                        .lock()
                        .unwrap()
                        .push(headers["x-session-token"].to_str().unwrap().to_string());
                    master
                };
                Response::builder()
                    .header("content-type", "application/octet-stream")
                    .body(Body::from(body))
                    .unwrap()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = temp_dir();
    let client = make_client(ServerRegion::Jp, &url, &root, |_| {}).await;
    std::fs::write(
        root.join("accounts/1.json"),
        r#"{"userId":"1","deviceId":"d","credential":"c"}"#,
    )
    .unwrap();
    client.init().await.unwrap();
    let updater = local_updater(&client, Vec::new());
    let capture = crate::telemetry::testing::capture();

    updater.check_update().await;
    assert!(root.join("master/cards.json").exists());
    let count = logins.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(count, 2, "the startup login and the version check");
    assert_eq!(*split_tokens.lock().unwrap(), vec!["checked-session"]);
    let persisted: VersionInfo =
        sonic_rs::from_slice(&std::fs::read(root.join("version.json")).unwrap()).unwrap();
    assert_eq!(persisted.data_version, "6.0.0.49");
    assert_eq!(
        capture.gauge(
            crate::telemetry::names::MASTER_LAST_RESULT,
            &[("region", "jp"), ("result", "ok")]
        ),
        Some(1.0)
    );
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn check_update_returns_cleanly_without_session_or_version_file() {
    let root = temp_dir();
    let capture = crate::telemetry::testing::capture();
    let updater = make_updater(ServerRegion::Jp, "http://127.0.0.1:1", &root, Vec::new()).await;
    updater.check_update().await;
    std::fs::remove_file(&updater.ctx.config().version_path).unwrap();
    updater.check_update().await;
    let jp = ("region", "jp");
    assert_eq!(
        capture.counter(
            crate::telemetry::names::MASTER_RUNS,
            &[jp, ("result", "failed")]
        ),
        2
    );
    assert!(capture
        .gauge(crate::telemetry::names::MASTER_LAST_RUN, &[jp])
        .is_some());
    std::fs::remove_dir_all(root).unwrap();
}

/// The probe of a Nuverse version newer than `version_info` (cdnVersion 160,
/// a new assetVersion): a check calls the asset updaters and produces it.
fn nuverse_probe() -> Vec<u8> {
    serde_json::to_vec(&LoginProbeResponse {
        ok: true,
        kind: None,
        message: None,
        data_version: "6.0.0.49".to_string(),
        asset_version: "6.0.0.2".to_string(),
        asset_hash: "new-asset".to_string(),
        cdn_version: 160,
        suite_master_split_path: Vec::new(),
        app_version: String::new(),
        app_hash: String::new(),
    })
    .unwrap()
}

/// Release §8: the producer reconciles its git mirror when the version did
/// not change (once after a start, then while a push is pending), as the
/// syncer does: a commit a failed push left behind is not stuck until the
/// next version.
#[tokio::test]
async fn the_producer_reconciles_git_without_a_new_version() {
    let probe = LoginProbeResponse {
        ok: true,
        kind: None,
        message: None,
        data_version: version_info().data_version,
        asset_version: version_info().asset_version,
        asset_hash: version_info().asset_hash,
        cdn_version: version_info().cdn_version,
        suite_master_split_path: Vec::new(),
        app_version: String::new(),
        app_hash: String::new(),
    };
    let (url, server) = spawn_server(Reply {
        status: 200,
        content_type: "application/json",
        body: serde_json::to_vec(&probe).unwrap(),
    })
    .await;
    let root = temp_dir();
    let config = test_config(&url, &root, |_| {});
    let region = ServerRegion::Cn;
    let state = Arc::new(VersionState::for_server(region, &config));
    let ctx = RegionContext::new(
        region,
        config,
        SekaiClient::build_http_client(None).unwrap(),
        None,
        state,
    )
    .unwrap();
    let git = crate::config::GitConfig {
        enabled: true,
        ..serde_yaml::from_str("{}").unwrap()
    };
    let updater = MasterUpdater::new(
        Arc::new(ctx),
        Box::new(remote_source(region, &url)),
        Some(&git),
        None,
        Vec::new(),
        None,
        crate::ingest_engine::DEFAULT_INGEST_CONCURRENCY,
    );
    let before = std::fs::read(root.join("version.json")).unwrap();
    assert!(updater.publisher.git_push_pending());
    updater.check_update().await;
    assert_eq!(updater.status().snapshot().last_result, Some("no_change"));
    assert_eq!(std::fs::read(root.join("version.json")).unwrap(), before);
    // No master directory here, so the push fails; what matters is that it
    // was attempted without a version, and stays pending for the next check.
    let state = updater.publisher.git_state().expect("a push was attempted");
    assert!(!state.ok);
    assert!(updater.publisher.git_push_pending());
    assert_eq!(updater.publisher.git_failures(), 1);
    // A failed reconcile backs off: the next check does not push again
    // until the backoff runs out.
    updater.check_update().await;
    assert_eq!(updater.publisher.git_failures(), 1);
    updater.publisher.expire_git_backoff();
    updater.check_update().await;
    assert_eq!(updater.publisher.git_failures(), 2);
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

/// A busy asset updater (409 "job running", retried every 60 s) no longer
/// holds back the master: the check publishes while the calls go on in the
/// background, and the next check does not start them again.
#[tokio::test]
async fn asset_updater_calls_do_not_block_the_publish() {
    let (busy, hits, busy_task) =
        spawn_counting_server(409, r#"{"error":"job already running"}"#).await;
    let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
    let (url, server) = spawn_update_server(UpdateReply {
        probe: nuverse_probe(),
        master: cryptor
            .pack(&serde_json::json!({"cards": [{"id": 1}]}))
            .unwrap(),
    })
    .await;
    let root = temp_dir();
    let updater = remote_updater_with(
        ServerRegion::Cn,
        &url,
        &root,
        vec![AssetUpdaterInfo {
            url: busy,
            authorization: String::new(),
            regions: Vec::new(),
        }],
    );
    tokio::time::timeout(Duration::from_secs(10), updater.check_update())
        .await
        .expect("the check does not wait for the asset updater");
    let persisted: VersionInfo =
        sonic_rs::from_slice(&std::fs::read(root.join("version.json")).unwrap()).unwrap();
    assert_eq!(persisted.cdn_version, 160, "published");
    assert!(root.join("master/cards.json").exists());
    // The call was made (in the background) and is waiting out its 409.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while hits.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        assert!(std::time::Instant::now() < deadline, "asset updater called");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(updater.asset_updaters.is_running());
    // The same version's calls are not started twice.
    updater.asset_updaters.notify(AssetUpdaterPayload::new(
        ServerRegion::Cn,
        "6.0.0.2",
        "new-asset",
        // The account node reported no appVersion.
        "",
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    // A newer version replaces them.
    updater.asset_updaters.notify(AssetUpdaterPayload::new(
        ServerRegion::Cn,
        "6.0.0.3",
        "newer-asset",
        "6.0.2",
    ));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while hits.load(std::sync::atomic::Ordering::SeqCst) < 2 {
        assert!(std::time::Instant::now() < deadline, "newer version called");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    busy_task.abort();
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

/// `/health` and the metrics see the producer: the last check, the step a
/// failure happened in, the failure streak and the backoff.
#[tokio::test]
async fn producer_status_records_checks_failures_and_backoff() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let (url, server) = spawn_update_server(UpdateReply {
        probe: nuverse_probe(),
        master: b"not a master payload".to_vec(),
    })
    .await;
    let root = temp_dir();
    let updater = remote_updater(ServerRegion::Cn, &url, &root);
    assert_eq!(updater.status().snapshot(), ProducerSnapshot::default());

    updater.check_update().await;
    let failed = updater.status().snapshot();
    assert_eq!(failed.last_result, Some("failed"));
    assert_eq!(failed.consecutive_failures, 1);
    let error = failed.last_error.clone().unwrap();
    assert_eq!(error.step, "download");
    assert!(error.kind.is_some());
    let until = failed.backoff_until.expect("held back");
    assert!(until > failed.last_check_at.unwrap());
    let cn = ("region", "cn");
    assert_eq!(
        capture.counter(names::MASTER_FAILURES, &[cn, ("step", "download")]),
        1
    );
    assert_eq!(
        capture.gauge(names::MASTER_CONSECUTIVE_FAILURES, &[cn]),
        Some(1.0)
    );
    assert_eq!(
        capture.gauge(names::MASTER_BACKOFF_UNTIL, &[cn]),
        Some(until as f64 / 1000.0)
    );

    // Held back: the streak stays, the backoff is still reported.
    updater.check_update().await;
    let held = updater.status().snapshot();
    assert_eq!(held.last_result, Some("backoff"));
    assert_eq!(held.consecutive_failures, 1);
    assert_eq!(held.backoff_until, Some(until));
    server.abort();

    // A version file that cannot be read is a failure of its own step.
    std::fs::remove_file(root.join("version.json")).unwrap();
    updater.check_update().await;
    let missing = updater.status().snapshot();
    assert_eq!(missing.last_error.unwrap().step, "version_file");
    assert_eq!(missing.consecutive_failures, 2);
    std::fs::remove_dir_all(root).unwrap();
}

/// The maintenance log lines: once when it starts, "over" only when a check
/// gets through afterwards, and a neutral line when the next check fails for
/// another reason (a failure does not show the game is back).
#[test]
fn maintenance_transition_says_over_only_when_a_check_gets_through() {
    use crate::telemetry::MasterRunResult as R;
    let m = Some(R::Maintenance.as_str());
    assert_eq!(
        maintenance_transition(None, R::Maintenance),
        Some(MaintenanceTransition::Started)
    );
    assert_eq!(
        maintenance_transition(Some(R::Failed.as_str()), R::Maintenance),
        Some(MaintenanceTransition::Started)
    );
    assert_eq!(maintenance_transition(m, R::Maintenance), None);
    for result in [R::Ok, R::NoChange, R::Backoff] {
        assert_eq!(
            maintenance_transition(m, result),
            Some(MaintenanceTransition::Over),
            "{result:?}"
        );
    }
    assert_eq!(
        maintenance_transition(m, R::Failed),
        Some(MaintenanceTransition::NoLongerReported)
    );
    for last in [
        None,
        Some("ok"),
        Some("no_change"),
        Some("failed"),
        Some("backoff"),
    ] {
        for result in [R::Ok, R::NoChange, R::Failed, R::Backoff] {
            assert_eq!(
                maintenance_transition(last, result),
                None,
                "{last:?} {result:?}"
            );
        }
    }
}

/// A version check that finds the game under maintenance is a result of
/// its own: it adds no failure, neither extends nor resets the streak and
/// leaves a failing version's backoff alone. A real failure after it still
/// counts, and a success resets.
#[tokio::test]
async fn maintenance_is_not_a_failure_of_the_producer() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let maintenance = serde_json::to_vec(&LoginProbeResponse {
        ok: false,
        kind: Some("under_maintenance".to_string()),
        message: Some("Server is under maintenance".to_string()),
        data_version: String::new(),
        asset_version: String::new(),
        asset_hash: String::new(),
        cdn_version: 0,
        suite_master_split_path: Vec::new(),
        app_version: String::new(),
        app_hash: String::new(),
    })
    .unwrap();
    let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
    let good_master = cryptor
        .pack(&serde_json::json!({"cards": [{"id": 1}]}))
        .unwrap();
    // (probe, master) the fake account node and CDN answer with.
    let reply = Arc::new(parking_lot::Mutex::new((
        maintenance.clone(),
        b"not a master payload".to_vec(),
    )));
    let app = Router::new().fallback({
        let reply = reply.clone();
        move |uri: axum::http::Uri| {
            let (probe, master) = reply.lock().clone();
            async move {
                let (content_type, body) = if uri.path().ends_with("/internal/login-probe") {
                    ("application/json", probe)
                } else {
                    ("application/octet-stream", master)
                };
                Response::builder()
                    .header("content-type", content_type)
                    .body(Body::from(body))
                    .unwrap()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = temp_dir();
    let updater = remote_updater(ServerRegion::Cn, &url, &root);
    let cn = ("region", "cn");
    let failures = || capture.counter(names::MASTER_FAILURES, &[cn]);

    // Maintenance from the start: nothing counts.
    for _ in 0..2 {
        updater.check_update().await;
    }
    let snapshot = updater.status().snapshot();
    assert_eq!(snapshot.last_result, Some("maintenance"));
    assert_eq!(snapshot.consecutive_failures, 0);
    assert!(snapshot.last_error.is_none() && snapshot.backoff_until.is_none());
    assert_eq!(failures(), 0);
    assert_eq!(
        capture.counter(names::MASTER_RUNS, &[cn, ("result", "maintenance")]),
        2
    );
    assert_eq!(
        capture.gauge(names::MASTER_LAST_RESULT, &[cn, ("result", "maintenance")]),
        Some(1.0)
    );
    assert_eq!(
        capture.gauge(names::MASTER_LAST_RESULT, &[cn, ("result", "failed")]),
        Some(0.0)
    );
    assert_eq!(
        capture.gauge(names::MASTER_CONSECUTIVE_FAILURES, &[cn]),
        Some(0.0)
    );
    assert!(updater.backoff.lock().state.is_none());

    // The game is back with a new version whose payload is broken.
    reply.lock().0 = nuverse_probe();
    updater.check_update().await;
    let failed = updater.status().snapshot();
    assert_eq!(failed.last_result, Some("failed"));
    assert_eq!(failed.consecutive_failures, 1);
    let until = failed.backoff_until.expect("held back");
    assert_eq!(failures(), 1);

    // Maintenance again: the streak, the error and the backoff stay.
    reply.lock().0 = maintenance.clone();
    for _ in 0..3 {
        updater.check_update().await;
    }
    let during = updater.status().snapshot();
    assert_eq!(during.last_result, Some("maintenance"));
    assert_eq!(during.consecutive_failures, 1);
    assert_eq!(during.last_error, failed.last_error);
    assert_eq!(during.backoff_until, Some(until));
    assert_eq!(updater.backoff.lock().state.as_ref().unwrap().failures, 1);
    assert_eq!(failures(), 1);
    assert_eq!(
        capture.gauge(names::MASTER_CONSECUTIVE_FAILURES, &[cn]),
        Some(1.0)
    );

    // A real failure after the maintenance still counts.
    reply.lock().0 = nuverse_probe();
    updater.backoff.lock().expire();
    updater.check_update().await;
    let again = updater.status().snapshot();
    assert_eq!(again.last_result, Some("failed"));
    assert_eq!(again.consecutive_failures, 2);
    assert_eq!(updater.backoff.lock().state.as_ref().unwrap().failures, 2);

    // Recovery resets.
    reply.lock().1 = good_master;
    updater.backoff.lock().expire();
    updater.check_update().await;
    let ok = updater.status().snapshot();
    assert_eq!(ok.last_result, Some("ok"));
    assert_eq!(ok.consecutive_failures, 0);
    assert!(ok.backoff_until.is_none());
    assert!(root.join("master/cards.json").exists());
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

/// Report §3.5 through the producer: an update re-run at the same version
/// (an ingest retry, a save that failed) is not the second dump of the
/// two-dump rule; the next version is.
#[tokio::test]
async fn a_same_version_re_dump_does_not_complete_the_two_dump_rule() {
    let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
    let body = cryptor
        .pack(&serde_json::json!({"a": [], "b": [], "c": [], "d": []}))
        .unwrap();
    let (url, server) = spawn_server(Reply {
        status: 200,
        content_type: "application/octet-stream",
        body,
    })
    .await;
    let root = temp_dir();
    let client = make_client(ServerRegion::Jp, &url, &root, |_| {}).await;
    let updater = local_updater(&client, Vec::new());
    let splits = SessionSplits::new(&client, cp_session());
    let master = root.join("master");
    std::fs::create_dir_all(&master).unwrap();
    std::fs::write(master.join("dropped.json"), "[]").unwrap();
    let login = |data_version: &str| {
        let mut login = login_response();
        login.data_version = data_version.to_string();
        login.suite_master_split_path = vec!["/a".to_string()];
        login
    };
    for _ in 0..3 {
        updater
            .update_master_data(&splits, &login("6.0.0.49"))
            .await
            .unwrap();
        assert!(
            master.join("dropped.json").exists(),
            "same version: pending"
        );
    }
    updater
        .update_master_data(&splits, &login("6.0.0.50"))
        .await
        .unwrap();
    assert!(
        !master.join("dropped.json").exists(),
        "missed by two versions"
    );
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}
