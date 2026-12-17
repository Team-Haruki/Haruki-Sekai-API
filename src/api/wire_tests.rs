//! Golden tests of the node-to-node wire contract: every `/internal` DTO and
//! envelope against the committed bytes in `src/testdata/wire/`, the notices
//! nodes send each other, and the exact responses the `/internal` handlers
//! produce for their fixed outcomes.
//!
//! Nodes of different versions talk to each other during every rollout, so
//! these bytes are a protocol: a field rename, a reordered struct field or a
//! dropped `skip_serializing_if` changes them. If a test here fails, the
//! change is a wire change; make it additive (new optional fields only) and
//! update the fixture deliberately.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tower::ServiceExt;

use crate::api::internal::{
    manifest_content_hash, EgressSwitchRequest, MasterManifest, MasterUpdatedNotice,
};
use crate::client::egress::EgressStatus;
use crate::config::ServerRegion;
use crate::test_support::{app_state, fake_peer, remote_router};
use crate::upstream::{
    AccountPushRequest, AppIdentityRequest, GameStreamRequest, ImageKind, InternalApiRequest,
    InternalApiResponse, InternalImageRequest, LoginProbeRequest, LoginProbeResponse,
};
use crate::AppState;
use sekai_core::version::VersionInfo;

/// The committed wire bytes of `name` (one line; the trailing newline is
/// not part of the message).
fn fixture(name: &str) -> String {
    let path = format!("{}/src/testdata/wire/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .trim_end_matches('\n')
        .to_string()
}

/// Parse the fixture and serialize it again: the bytes must not move.
fn round_trip<T: Serialize + DeserializeOwned>(name: &str) -> T {
    let wire = fixture(name);
    let value: T = serde_json::from_str(&wire).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(serde_json::to_string(&value).unwrap(), wire, "{name}");
    value
}

#[test]
fn internal_api_envelopes_round_trip() {
    let get: InternalApiRequest = round_trip("internal_api_request_get.json");
    assert_eq!(get.method, "GET");
    assert!(get.params.is_none() && get.body.is_none());
    let post: InternalApiRequest = round_trip("internal_api_request_post.json");
    assert_eq!(post.params.unwrap()["isLottery"], "True");

    // Game data keeps the game's key order (serde_json preserve_order).
    let ok: InternalApiResponse = round_trip("internal_api_response_ok.json");
    let keys: Vec<&String> = ok
        .data
        .as_ref()
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(keys, ["zeta", "alpha", "list", "empty"]);
    assert_eq!((ok.ok, ok.status), (true, Some(200)));

    let error: InternalApiResponse = round_trip("internal_api_response_error.json");
    assert_eq!(error.kind.as_deref(), Some("session_error"));
    assert!(error.status.is_none() && error.data.is_none());
    let with_status: InternalApiResponse = round_trip("internal_api_response_error_status.json");
    assert_eq!(with_status.status, Some(418));
}

#[test]
fn node_requests_round_trip() {
    let image: InternalImageRequest = round_trip("internal_image_request.json");
    assert_eq!(image.kind, ImageKind::NuverseMysekai);
    let probe: LoginProbeRequest = round_trip("login_probe_request.json");
    assert_eq!(probe.server, "cn");
    let identity: AppIdentityRequest = round_trip("app_identity_request.json");
    assert_eq!(identity.app_version, "6.1.0");
    let push: AccountPushRequest = round_trip("account_push_request.json");
    assert_eq!((push.accounts.len(), push.clear), (2, false));
    // Account objects travel with their own key order.
    let keys: Vec<&String> = push.accounts[0].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["userId", "deviceId", "accessToken"]);
    let clear: AccountPushRequest = round_trip("account_push_clear.json");
    assert!(clear.clear && clear.accounts.is_empty());
    let stream: GameStreamRequest = round_trip("game_stream_request.json");
    assert_eq!(stream.path, "/suite/master/split/1");
}

#[test]
fn login_probe_responses_round_trip() {
    let ok: LoginProbeResponse = round_trip("login_probe_response_ok.json");
    assert_eq!(ok.cdn_version, 12);
    assert_eq!(ok.suite_master_split_path.len(), 2);
    // The error form is what `post_login_probe` emits: every version field
    // present and empty.
    let error: LoginProbeResponse = round_trip("login_probe_response_error.json");
    assert_eq!(error.kind.as_deref(), Some("no_account"));
}

#[test]
fn master_manifests_and_version_files_round_trip() {
    let manifest: MasterManifest = round_trip("master_manifest.json");
    assert_eq!(manifest.files.len(), 2);
    // contentHash = sha256 over "name:sha256\n" lines in file-name order
    // (the fixture's value was computed independently of this crate).
    assert_eq!(
        manifest_content_hash(&manifest.files),
        manifest.content_hash
    );
    assert_eq!(
        crate::registry::state::content_hash(&manifest),
        manifest.content_hash
    );
    let mut unhashed = manifest.clone();
    unhashed.content_hash.clear();
    assert_eq!(
        crate::registry::state::content_hash(&unhashed),
        manifest.content_hash,
        "a manifest without contentHash (older snapshot) gets the same digest"
    );
    // No gitCommit outside a repository: the key is omitted, contentHash is not.
    let bare: MasterManifest = round_trip("master_manifest_no_git.json");
    assert!(bare.git_commit.is_none());
    // The version file (and `__haruki_version__.json` in a bundle, and
    // GET /internal/master/{server}/version).
    let version: VersionInfo = round_trip("version_info.json");
    assert_eq!(version.cdn_version, 7);
}

#[test]
fn image_kinds_and_content_types() {
    let cases = [
        (ImageKind::CpMysekai, "cp_mysekai", "image/png"),
        (
            ImageKind::CpProfileCardThumbnail,
            "cp_profile_card_thumbnail",
            "image/png",
        ),
        (
            ImageKind::CpMusicScore,
            "cp_music_score",
            "application/octet-stream",
        ),
        (
            ImageKind::CpHousingThumbnail,
            "cp_housing_thumbnail",
            "image/png",
        ),
        (
            ImageKind::NuverseHousingThumbnail,
            "nuverse_housing_thumbnail",
            "image/png",
        ),
        (ImageKind::NuverseMysekai, "nuverse_mysekai", "image/png"),
    ];
    for (kind, wire, content_type) in cases {
        assert_eq!(serde_json::to_string(&kind).unwrap(), format!("\"{wire}\""));
        // Never JSON: that is what tells image bytes from an error envelope.
        assert_eq!(kind.content_type(), content_type);
    }
}

/// Peers of other versions: unknown fields are ignored and missing optional
/// fields take their defaults, which is what makes additive changes safe.
#[test]
fn receivers_tolerate_older_and_newer_peers() {
    let response: InternalApiResponse =
        serde_json::from_str(r#"{"ok":true,"data":{"a":1},"newField":"x"}"#).unwrap();
    assert!(response.ok && response.status.is_none());
    let probe: LoginProbeResponse =
        serde_json::from_str(r#"{"ok":false,"kind":"network","message":"m"}"#).unwrap();
    assert_eq!((probe.cdn_version, probe.app_version.as_str()), (0, ""));
    let push: AccountPushRequest =
        serde_json::from_str(r#"{"server":"jp","accounts":[]}"#).unwrap();
    assert!(!push.clear, "an empty set without clear is not a clear");
    let identity: AppIdentityRequest = serde_json::from_str(r#"{"server":"jp"}"#).unwrap();
    assert!(identity.app_version.is_empty() && identity.app_hash.is_empty());
    let request: InternalApiRequest =
        serde_json::from_str(r#"{"server":"jp","method":"GET","path":"/system","extra":1}"#)
            .unwrap();
    assert!(request.params.is_none());
    let manifest: MasterManifest = serde_json::from_str(
        r#"{"server":"jp","appVersion":"","appHash":"","dataVersion":"1","assetVersion":"",
            "assetHash":"","cdnVersion":0,"generatedAt":"t","files":[]}"#,
    )
    .unwrap();
    assert!(manifest.content_hash.is_empty() && manifest.git_commit.is_none());
    let version: VersionInfo = serde_json::from_str(
        r#"{"appVersion":"1","appHash":"h","dataVersion":"d","assetVersion":"a"}"#,
    )
    .unwrap();
    assert_eq!((version.asset_hash.as_str(), version.cdn_version), ("", 0));
}

#[test]
fn receivers_read_egress_switches_and_both_update_notices() {
    let switch: EgressSwitchRequest =
        serde_json::from_str(&fixture("egress_switch_request.json")).unwrap();
    assert_eq!(
        (
            switch.server.as_str(),
            switch.egress.as_deref(),
            switch.hold
        ),
        ("cn", Some("relay-a"), Some(true))
    );
    let hold_only: EgressSwitchRequest =
        serde_json::from_str(r#"{"server":"cn","hold":false}"#).unwrap();
    assert!(hold_only.egress.is_none());
    // The owner's notice and the registry's richer one both parse.
    for name in [
        "master_updated_notice_owner.json",
        "registry_publish_notice.json",
    ] {
        let notice: MasterUpdatedNotice = serde_json::from_str(&fixture(name)).unwrap();
        assert_eq!(
            (notice.server.as_str(), notice.data_version.as_str()),
            ("jp", "6.0.0.48"),
            "{name}"
        );
    }
}

#[test]
fn egress_status_serializes_every_field_in_order() {
    let status = EgressStatus {
        active: "relay-a".to_string(),
        primary: false,
        routes: vec!["local".to_string(), "relay-a".to_string()],
        hold: true,
        gated: true,
        gate_secs_left: Some(42),
        gate_reason: Some("identity"),
        last_success_at: Some(1_700_000_000_000),
        last_error: Some("login refused".to_string()),
        switches: 3,
        last_switch_at: Some(1_700_000_000_001),
        last_switch_reason: Some("operator".to_string()),
        failback_in_secs: Some(1800),
    };
    assert_eq!(
        serde_json::to_string(&status).unwrap(),
        fixture("egress_status.json")
    );
}

#[test]
fn registry_publish_notice_bytes() {
    let manifest: MasterManifest = serde_json::from_str(&fixture("master_manifest.json")).unwrap();
    let mut previous = manifest.clone();
    previous.files[1].sha256 = "0".repeat(64);
    previous
        .files
        .push(sekai_core::manifest::MasterManifestFile {
            name: "gone.json".to_string(),
            size: 1,
            sha256: "1".repeat(64),
        });
    let notice = crate::registry::service::publish_notice(&manifest, Some(&previous));
    assert_eq!(
        serde_json::to_string(&notice).unwrap(),
        fixture("registry_publish_notice.json")
    );
}

/// Path, bearer and body of each request a fake peer received.
type Received = Arc<parking_lot::Mutex<Vec<(String, Option<String>, String)>>>;

#[tokio::test]
async fn owner_notice_bytes_and_bearer() {
    let seen: Received = Arc::default();
    let record = seen.clone();
    let app = axum::Router::new().fallback(
        move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: String| {
            let record = record.clone();
            async move {
                let auth = headers
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_string());
                record.lock().push((uri.path().to_string(), auth, body));
                StatusCode::OK
            }
        },
    );
    let url = crate::test_support::serve(app).await;
    let peers = [
        crate::config::MasterSyncPeer {
            url: format!("{url}/"),
            token: "peer-token".to_string(),
        },
        crate::config::MasterSyncPeer {
            url,
            token: String::new(),
        },
    ];
    crate::updater::master::notify_sync_peers(
        &reqwest::Client::new(),
        ServerRegion::Jp,
        &peers,
        "6.0.0.48",
    )
    .await;
    let seen = seen.lock().clone();
    let expected = fixture("master_updated_notice_owner.json");
    assert_eq!(
        seen,
        [
            (
                "/internal/master-updated".to_string(),
                Some("Bearer peer-token".to_string()),
                expected.clone()
            ),
            ("/internal/master-updated".to_string(), None, expected),
        ]
    );
}

// ---------------------------------------------------------------- handlers

const TOKEN: &str = "internal-secret";

async fn call(
    state: &Arc<AppState>,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> (StatusCode, Option<String>, String) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = bearer {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = crate::api::create_router(state.clone())
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        content_type,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

/// Each `/internal` route with a body its extractor accepts.
const ROUTES: &[(&str, &str, Option<&str>)] = &[
    (
        "POST",
        "/internal/sekai-api",
        Some(r#"{"server":"jp","method":"GET","path":"/system"}"#),
    ),
    (
        "POST",
        "/internal/sekai-image",
        Some(r#"{"server":"jp","kind":"cp_mysekai","param1":"a","param2":"b"}"#),
    ),
    ("POST", "/internal/login-probe", Some(r#"{"server":"jp"}"#)),
    (
        "POST",
        "/internal/game-stream",
        Some(r#"{"server":"jp","path":"/x"}"#),
    ),
    (
        "POST",
        "/internal/app-identity",
        Some(r#"{"server":"jp","appVersion":"1.0.0"}"#),
    ),
    (
        "POST",
        "/internal/accounts",
        Some(r#"{"server":"jp","accounts":[]}"#),
    ),
    ("GET", "/internal/egress", None),
    (
        "PUT",
        "/internal/egress",
        Some(r#"{"server":"jp","hold":true}"#),
    ),
    ("GET", "/internal/master/jp/version", None),
    ("GET", "/internal/master/jp/bundle", None),
    ("GET", "/internal/master/jp/manifest", None),
    (
        "POST",
        "/internal/master-updated",
        Some(r#"{"server":"jp","dataVersion":"1"}"#),
    ),
];

// No token configured: every route is indistinguishable from an unknown
// one. A wrong or missing bearer is 401. Both have empty bodies.
#[tokio::test]
async fn internal_auth_answers_404_or_401_with_empty_bodies() {
    let open = Arc::new(app_state("backend: {}"));
    let mut gated = app_state("backend: {}");
    gated.config.backend.internal_token = TOKEN.to_string();
    let gated = Arc::new(gated);
    for (method, path, body) in ROUTES {
        let (status, _, text) = call(&open, method, path, Some(TOKEN), *body).await;
        assert_eq!(
            (status, text.as_str()),
            (StatusCode::NOT_FOUND, ""),
            "{path}"
        );
        for bearer in [None, Some("wrong")] {
            let (status, _, text) = call(&gated, method, path, bearer, *body).await;
            assert_eq!(
                (status, text.as_str()),
                (StatusCode::UNAUTHORIZED, ""),
                "{method} {path} {bearer:?}"
            );
        }
    }
}

// Request-level failures still answer 200 with an error envelope: a non-200
// transport status means "this node is broken" to the caller and triggers
// failover, a game or request problem must not.
#[tokio::test]
async fn internal_error_envelopes_are_exact() {
    let mut state = app_state("backend: {}\nservers:\n  en: {}");
    state.config.backend.internal_token = TOKEN.to_string();
    let state = Arc::new(state);
    let invalid =
        r#"{"ok":false,"kind":"invalid_server_region","message":"Invalid server region: xx"}"#;
    let no_client = r#"{"ok":false,"kind":"no_client","message":"No client available"}"#;
    let cases: &[(&str, &str, Option<&str>, &str)] = &[
        (
            "POST",
            "/internal/sekai-api",
            Some(r#"{"server":"xx","method":"GET","path":"/system"}"#),
            invalid,
        ),
        (
            "POST",
            "/internal/sekai-api",
            Some(r#"{"server":"jp","method":"GET","path":"/system"}"#),
            no_client,
        ),
        (
            "POST",
            "/internal/sekai-image",
            Some(r#"{"server":"jp","kind":"cp_mysekai","param1":"a","param2":"b"}"#),
            no_client,
        ),
        (
            "POST",
            "/internal/login-probe",
            Some(r#"{"server":"xx"}"#),
            invalid,
        ),
        (
            "POST",
            "/internal/login-probe",
            Some(r#"{"server":"jp"}"#),
            no_client,
        ),
        (
            "POST",
            "/internal/game-stream",
            Some(r#"{"server":"jp","path":"/x"}"#),
            no_client,
        ),
        (
            "POST",
            "/internal/accounts",
            Some(r#"{"server":"jp","accounts":[]}"#),
            no_client,
        ),
        (
            "PUT",
            "/internal/egress",
            Some(r#"{"server":"jp","hold":true}"#),
            no_client,
        ),
        (
            "POST",
            "/internal/app-identity",
            Some(r#"{"server":"jp","appVersion":"1.0.0"}"#),
            r#"{"ok":false,"kind":"not_found","message":"Not found: region jp not configured"}"#,
        ),
        (
            "POST",
            "/internal/app-identity",
            Some(r#"{"server":"en","appVersion":"1.0.0"}"#),
            r#"{"ok":false,"kind":"not_found","message":"Not found: version_path not configured"}"#,
        ),
        ("GET", "/internal/master/xx/version", None, invalid),
        (
            "GET",
            "/internal/master/en/manifest",
            None,
            r#"{"ok":false,"kind":"not_found","message":"Not found: master_dir not configured"}"#,
        ),
        (
            "GET",
            "/internal/master/en/bundle",
            None,
            r#"{"ok":false,"kind":"not_found","message":"Not found: master_dir not configured"}"#,
        ),
        (
            "POST",
            "/internal/master-updated",
            Some(r#"{"server":"jp","dataVersion":"1"}"#),
            r#"{"ok":false,"kind":"not_found","message":"Not found: no master sync configured for region jp"}"#,
        ),
        (
            "GET",
            "/internal/egress",
            None,
            r#"{"ok":true,"status":200,"data":{}}"#,
        ),
    ];
    for (method, path, body, expected) in cases {
        let (status, content_type, text) = call(&state, method, path, Some(TOKEN), *body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}");
        assert_eq!(content_type.as_deref(), Some("application/json"), "{path}");
        assert_eq!(text, *expected, "{method} {path} {body:?}");
    }
}

// The version endpoint answers the bare version file (re-serialized in
// field order), not an envelope.
#[tokio::test]
async fn master_version_endpoint_serves_the_bare_version_file() {
    let root = std::env::temp_dir().join(format!("haruki_wire_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("version.json");
    // Reordered keys and pretty layout on disk.
    std::fs::write(
        &path,
        r#"{
  "cdnVersion": 7,
  "dataVersion": "6.0.0.48",
  "appVersion": "6.0.2",
  "appHash": "app-hash",
  "assetVersion": "6.0.0.1",
  "assetHash": "asset-hash"
}"#,
    )
    .unwrap();
    let mut state = app_state("backend: {}\nservers:\n  jp: {}");
    state.config.backend.internal_token = TOKEN.to_string();
    state
        .config
        .servers
        .get_mut(&ServerRegion::Jp)
        .unwrap()
        .version_path = path.to_string_lossy().into_owned();
    let state = Arc::new(state);
    let (status, content_type, text) = call(
        &state,
        "GET",
        "/internal/master/jp/version",
        Some(TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert_eq!(text, fixture("version_info.json"));
    std::fs::remove_dir_all(root).unwrap();
}

// Internal handlers execute on `state.clients` only, never through
// `state.routers`: a region this node routes to a peer but has no local
// client for is "no client" here, and nothing is forwarded. That is what
// keeps forwarding to one hop (no loops between nodes).
#[tokio::test]
async fn internal_handlers_never_use_the_region_router() {
    let (url, hits) = fake_peer(serde_json::json!({"forwarded": true})).await;
    let mut state = app_state("backend: {}\nservers:\n  jp: {}");
    state.config.backend.internal_token = TOKEN.to_string();
    state
        .routers
        .insert(ServerRegion::Jp, remote_router(ServerRegion::Jp, &url));
    let state = Arc::new(state);
    // The public API does use the router (the fake peer is reachable).
    let (status, _, text) = call(&state, "GET", "/api/jp/system", None, None).await;
    assert_eq!(
        (status, text.as_str()),
        (StatusCode::OK, r#"{"forwarded":true}"#)
    );
    let before = hits.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(before, 1);
    for (method, path, body) in ROUTES {
        if path.starts_with("/internal/master/") {
            continue; // config-only endpoints, no game access
        }
        let (status, _, text) = call(&state, method, path, Some(TOKEN), *body).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(!text.contains("forwarded"), "{path}: {text}");
    }
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        before,
        "an internal call reached the peer"
    );
}

/// A JP game server stand-in: every `/auth` login answers `login` (packed
/// with the test key), anything else an empty object.
async fn fake_game(key: &str, iv: &str, login: serde_json::Value) -> String {
    let cryptor = sekai_crypto::SekaiCryptor::from_hex(key, iv).unwrap();
    let login = cryptor.pack(&login).unwrap();
    let other = cryptor.pack(&serde_json::json!({})).unwrap();
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let body = if uri.path().contains("/auth") {
            login.clone()
        } else {
            other.clone()
        };
        async move { ([("content-type", "application/octet-stream")], body) }
    });
    crate::test_support::serve(app).await
}

// The success bodies each `/internal` handler emits, byte for byte. The
// shapes differ on purpose and callers depend on them: accounts and egress
// use the data envelope with `status`, app-identity (the sekai-apphash
// timer) has no `status`, master-updated carries only a message, and the
// login probe is the bare probe object, not an envelope.
#[tokio::test]
async fn internal_success_bodies_are_exact() {
    const KEY: &str = "00112233445566778899aabbccddeeff";
    const IV: &str = "ffeeddccbbaa99887766554433221100";
    let root = std::env::temp_dir().join(format!("haruki_wire_{}", uuid::Uuid::new_v4()));
    let accounts = root.join("accounts");
    let master = root.join("master");
    std::fs::create_dir_all(&accounts).unwrap();
    std::fs::create_dir_all(&master).unwrap();
    let version_path = root.join("version.json");
    std::fs::write(
        &version_path,
        r#"{"appVersion":"6.4.1","appHash":"app-hash","dataVersion":"d","assetVersion":"a"}"#,
    )
    .unwrap();
    let game = fake_game(
        KEY,
        IV,
        serde_json::json!({
            "sessionToken": "token",
            "dataVersion": "6.4.0.10",
            "assetVersion": "6.4.0.20",
            "assetHash": "asset-hash",
            "cdnVersion": 12,
            "suiteMasterSplitPath": ["/suite/master/a", "/suite/master/b"]
        }),
    )
    .await;

    let mut state = app_state("backend: {}");
    state.config.backend.internal_token = TOKEN.to_string();
    let mut jp: crate::config::ServerConfig =
        serde_yaml::from_str("account_sync: {receive: true}").unwrap();
    jp.aes_key_hex = KEY.to_string();
    jp.aes_iv_hex = IV.to_string();
    jp.api_url = game;
    jp.account_dir = accounts.to_string_lossy().into_owned();
    jp.version_path = version_path.to_string_lossy().into_owned();
    jp.master_dir = master.to_string_lossy().into_owned();
    // A region this node pulls from an owner (unreachable here: the sync the
    // webhook starts fails in the background, the answer does not wait).
    let mut kr = jp.clone();
    kr.account_sync.receive = false;
    kr.master_sync.source_url = "http://127.0.0.1:9".to_string();
    state.config.servers.insert(ServerRegion::Jp, jp.clone());
    state.config.servers.insert(ServerRegion::Kr, kr);
    let client = crate::client::SekaiClient::new(
        ServerRegion::Jp,
        jp,
        None,
        None,
        crate::client::SekaiClient::build_http_client(None).unwrap(),
        None,
    )
    .await
    .unwrap();
    client.init().await.unwrap();
    state.clients.insert(ServerRegion::Jp, Arc::new(client));
    state.syncers = crate::updater::sync::build_syncers(
        &state.config,
        &std::collections::HashMap::new(),
        None,
        &std::collections::HashMap::new(),
    );
    let state = Arc::new(state);
    // A standby region refuses the login probe from peers, so the bytes are
    // pinned on the same node with JP not marked a standby in the node's
    // config; the account push needs the standby config. The client is the
    // same.
    let serving = {
        let mut serving = (*state).clone();
        serving
            .config
            .servers
            .get_mut(&ServerRegion::Jp)
            .unwrap()
            .account_sync
            .receive = false;
        Arc::new(serving)
    };

    let cases: &[(&str, &str, Option<&str>, &str)] = &[
        // Before any login: no last success, no switch, no gate.
        ("GET", "/internal/egress", None, "internal_egress_get.json"),
        (
            "PUT",
            "/internal/egress",
            Some(r#"{"server":"jp","hold":true}"#),
            "internal_egress_put.json",
        ),
        (
            "POST",
            "/internal/accounts",
            Some(
                r#"{"server":"jp","accounts":[{"userId":"1","deviceId":"device","credential":"credential"}]}"#,
            ),
            "internal_accounts_ok.json",
        ),
        (
            "POST",
            "/internal/login-probe",
            Some(r#"{"server":"jp"}"#),
            "login_probe_response_ok.json",
        ),
        (
            "POST",
            "/internal/app-identity",
            Some(r#"{"server":"jp","appVersion":"6.5.0","appHash":"new-hash"}"#),
            "internal_app_identity_ok.json",
        ),
        (
            "POST",
            "/internal/master-updated",
            Some(r#"{"server":"kr","dataVersion":"6.0.0.48"}"#),
            "internal_master_updated_ok.json",
        ),
    ];
    for (method, path, body, name) in cases {
        let node = if *path == "/internal/accounts" {
            &state
        } else {
            &serving
        };
        let (status, content_type, text) = call(node, method, path, Some(TOKEN), *body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}");
        assert_eq!(content_type.as_deref(), Some("application/json"), "{path}");
        assert_eq!(text, fixture(name), "{method} {path}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

// ------------------------------------------------------- capability tokens

// `ROUTES` (which the auth tests walk) is exactly the router's `/internal`
// endpoints, i.e. `sekai_internal::paths::ENDPOINTS` minus `/metrics`
// (tested on its own): a new endpoint cannot skip the auth tests.
#[test]
fn routes_cover_every_internal_endpoint() {
    let mut tested: Vec<(String, String)> = ROUTES
        .iter()
        .map(|(method, path, _)| {
            (
                method.to_string(),
                path.replace("/master/jp/", "/master/{server}/"),
            )
        })
        .collect();
    tested.sort();
    let mut endpoints: Vec<(String, String)> = sekai_internal::paths::ENDPOINTS
        .iter()
        .filter(|(_, path, _)| *path != sekai_internal::paths::METRICS)
        .map(|(method, path, _)| (method.to_string(), path.to_string()))
        .collect();
    endpoints.sort();
    assert_eq!(tested, endpoints);
}

/// The capability `sekai_internal` assigns to one of [`ROUTES`].
fn route_capability(method: &str, path: &str) -> sekai_internal::Capability {
    let template = path.replace("/master/jp/", "/master/{server}/");
    sekai_internal::paths::capability_of(method, &template)
        .unwrap_or_else(|| panic!("{method} {path} has no capability"))
}

fn capability_token(capability: sekai_internal::Capability) -> String {
    format!("token-{}", capability.as_str())
}

fn with_capability_tokens(state: &mut AppState) {
    let tokens = &mut state.config.backend.internal_tokens;
    tokens.game_relay = capability_token(sekai_internal::Capability::GameRelay);
    tokens.account_push = capability_token(sekai_internal::Capability::AccountPush);
    tokens.app_identity = capability_token(sekai_internal::Capability::AppIdentity);
    tokens.master_read = capability_token(sekai_internal::Capability::MasterRead);
    tokens.master_notify = capability_token(sekai_internal::Capability::MasterNotify);
    tokens.egress_admin = capability_token(sekai_internal::Capability::EgressAdmin);
    tokens.metrics = capability_token(sekai_internal::Capability::Metrics);
}

// Every route takes its own capability's token, refuses every other
// capability's token (401), and keeps taking the legacy token while it is
// configured. Without the legacy token a route whose capability has no token
// is disabled (404).
#[tokio::test]
async fn internal_routes_accept_their_capability_token_only() {
    let mut both = app_state("backend: {}");
    both.config.backend.internal_token = TOKEN.to_string();
    with_capability_tokens(&mut both);
    let both = Arc::new(both);
    let mut only_capabilities = app_state("backend: {}");
    with_capability_tokens(&mut only_capabilities);
    let only_capabilities = Arc::new(only_capabilities);

    for (method, path, body) in ROUTES {
        let own = route_capability(method, path);
        for state in [&both, &only_capabilities] {
            let (status, _, _) =
                call(state, method, path, Some(&capability_token(own)), *body).await;
            assert_eq!(status, StatusCode::OK, "{method} {path} own token");
            for other in sekai_internal::Capability::ALL {
                if other == own {
                    continue;
                }
                let (status, _, text) =
                    call(state, method, path, Some(&capability_token(other)), *body).await;
                assert_eq!(
                    (status, text.as_str()),
                    (StatusCode::UNAUTHORIZED, ""),
                    "{method} {path} with the {other:?} token"
                );
            }
        }
        let (status, _, _) = call(&both, method, path, Some(TOKEN), *body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path} legacy token");
        let (status, _, _) = call(&only_capabilities, method, path, Some(TOKEN), *body).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {path} legacy gone"
        );
    }

    // Only one capability configured: the others do not exist.
    let mut relay_only = app_state("backend: {}");
    relay_only.config.backend.internal_tokens.game_relay = "relay".to_string();
    let relay_only = Arc::new(relay_only);
    for (method, path, body) in ROUTES {
        let expected = if route_capability(method, path) == sekai_internal::Capability::GameRelay {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        let (status, _, _) = call(&relay_only, method, path, Some("relay"), *body).await;
        assert_eq!(status, expected, "{method} {path}");
    }
}

// `/metrics` is the `metrics` capability: its own token or the legacy one.
#[tokio::test]
async fn metrics_accepts_its_capability_token_and_the_legacy_token() {
    let mut state = app_state("backend: {}");
    state.config.backend.internal_token = TOKEN.to_string();
    with_capability_tokens(&mut state);
    let state = Arc::new(state);
    let metrics = capability_token(sekai_internal::Capability::Metrics);
    let relay = capability_token(sekai_internal::Capability::GameRelay);
    for (bearer, expected) in [
        (Some(metrics.as_str()), StatusCode::OK),
        (Some(TOKEN), StatusCode::OK),
        (Some(relay.as_str()), StatusCode::UNAUTHORIZED),
        (None, StatusCode::UNAUTHORIZED),
    ] {
        let (status, _, _) = call(&state, "GET", "/metrics", bearer, None).await;
        assert_eq!(status, expected, "{bearer:?}");
    }
    let mut capability_only = app_state("backend: {}");
    capability_only.config.backend.internal_tokens.game_relay = relay.clone();
    let capability_only = Arc::new(capability_only);
    let (status, _, _) = call(&capability_only, "GET", "/metrics", Some(&relay), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// Auth runs before the body is parsed: a caller without the token learns
// nothing from a malformed body (401/404, never the extractor's 4xx), while
// an authorized caller still gets the extractor's rejection.
#[tokio::test]
async fn internal_auth_runs_before_body_extraction() {
    let open = Arc::new(app_state("backend: {}"));
    let mut gated = app_state("backend: {}");
    gated.config.backend.internal_token = TOKEN.to_string();
    let gated = Arc::new(gated);
    for (method, path, body) in ROUTES {
        if body.is_none() {
            continue;
        }
        let malformed = Some("{not json");
        let (status, _, text) = call(&open, method, path, Some(TOKEN), malformed).await;
        assert_eq!(
            (status, text.as_str()),
            (StatusCode::NOT_FOUND, ""),
            "{path}"
        );
        for bearer in [None, Some("wrong")] {
            let (status, _, text) = call(&gated, method, path, bearer, malformed).await;
            assert_eq!(
                (status, text.as_str()),
                (StatusCode::UNAUTHORIZED, ""),
                "{method} {path} {bearer:?}"
            );
        }
        let (status, _, _) = call(&gated, method, path, Some(TOKEN), malformed).await;
        assert!(status.is_client_error(), "{method} {path}: {status}");
        assert_ne!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
    // A wrong method is answered after auth too: only an authorized caller
    // learns that the path exists (405).
    let (status, _, _) = call(&gated, "GET", "/internal/sekai-api", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = call(&open, "GET", "/internal/sekai-api", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(&gated, "GET", "/internal/sekai-api", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

// Requests carry the protocol header; requests without it are accepted
// (every golden test above sends none).
#[tokio::test]
async fn client_requests_carry_the_protocol_header() {
    let seen: Arc<parking_lot::Mutex<Vec<Option<String>>>> = Arc::default();
    let record = seen.clone();
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
        let record = record.clone();
        async move {
            record.lock().push(
                headers
                    .get(sekai_internal::PROTO_HEADER)
                    .map(|v| v.to_str().unwrap().to_string()),
            );
            StatusCode::OK
        }
    });
    let url = crate::test_support::serve(app).await;
    crate::updater::master::notify_sync_peers(
        &reqwest::Client::new(),
        ServerRegion::Jp,
        &[crate::config::MasterSyncPeer {
            url,
            token: String::new(),
        }],
        "1",
    )
    .await;
    assert_eq!(*seen.lock(), [Some("1".to_string())]);
}

// The success bodies the typed client reads are the ones the handlers write
// (`internal_success_bodies_are_exact` pins those bytes).
#[test]
fn success_fixtures_decode_into_the_typed_results() {
    let accounts: InternalApiResponse =
        serde_json::from_str(&fixture("internal_accounts_ok.json")).unwrap();
    let result: sekai_internal::AccountPushResult =
        serde_json::from_value(accounts.data.unwrap()).unwrap();
    assert!(result.changed);
    let identity: InternalApiResponse =
        serde_json::from_str(&fixture("internal_app_identity_ok.json")).unwrap();
    let result: sekai_internal::AppIdentityResult =
        serde_json::from_value(identity.data.unwrap()).unwrap();
    assert_eq!(result.app_version, "6.5.0");
    let version =
        sekai_internal::decode_master_version(fixture("version_info.json").as_bytes()).unwrap();
    assert_eq!(version.cdn_version, 7);
}
