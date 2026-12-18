use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicU16;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, Response as AxumResponse, StatusCode};
use axum::Router;
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use serde_json::json;

use super::super::account::{AccountType, SekaiAccountCP, SekaiAccountNuverse};
use super::super::account_provider::AccountProvider;
use super::super::credentials::{AccountFiles, CredentialKind, ProviderSource};
use super::accounts::{
    is_account_change, login_failure_is_transient, wait_for_account_change,
    wait_for_quiet_directory,
};
use super::calls::Sent;
use super::login::LoginCause;
use super::*;
use crate::client::account::SekaiAccount;
use crate::client::credentials::{FirstUse, LoginFailure, LoginStyle, Updates};
use crate::client::transport::{Exchange, GameRequest, SendFailure};
use crate::config::ProtocolFamily;
use sekai_core::version::VersionInfo;
use serde_json::Value as JsonValue;
use std::sync::atomic::Ordering;
use uuid::Uuid;

mod cluster;
mod protocol_wire;

const KEY: &str = "00112233445566778899aabbccddeeff";
const IV: &str = "ffeeddccbbaa99887766554433221100";

#[derive(Clone)]
struct StaticResponse {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    session_token: Option<&'static str>,
}

async fn static_handler(State(response): State<StaticResponse>) -> AxumResponse<Body> {
    let mut builder = AxumResponse::builder()
        .status(response.status)
        .header("content-type", response.content_type);
    if let Some(token) = response.session_token {
        builder = builder.header("x-session-token", token);
    }
    builder.body(Body::from(response.body)).unwrap()
}

async fn spawn_server(response: StaticResponse) -> (String, tokio::task::JoinHandle<()>) {
    spawn_app(Router::new().fallback(static_handler).with_state(response)).await
}

async fn spawn_app(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), task)
}

fn temp_dir(label: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("haruki_{label}_{}", Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn config(api_url: &str, root: &Path) -> ServerConfig {
    let mut config: ServerConfig = serde_yaml::from_str("{}").unwrap();
    config.api_url = api_url.to_string();
    config.account_dir = root.join("accounts").to_string_lossy().into_owned();
    config.version_path = root.join("version.json").to_string_lossy().into_owned();
    config.aes_key_hex = KEY.to_string();
    config.aes_iv_hex = IV.to_string();
    config
        .headers
        .insert("X-Test".to_string(), "yes".to_string());
    std::fs::create_dir_all(&config.account_dir).unwrap();
    std::fs::write(
        &config.version_path,
        r#"{"appVersion":"6.0.2","appHash":"hash","dataVersion":"data","assetVersion":"asset"}"#,
    )
    .unwrap();
    config
}

async fn make_client(region: ServerRegion, api_url: &str) -> (SekaiClient, std::path::PathBuf) {
    let root = temp_dir("client");
    let client = SekaiClient::new(
        region,
        config(api_url, &root),
        None,
        None,
        SekaiClient::build_http_client(None).unwrap(),
        None,
    )
    .await
    .unwrap();
    (client, root)
}

fn session(region: ServerRegion, user_id: &str) -> Arc<AccountSession> {
    let account = if region.family() == ProtocolFamily::Cp {
        AccountType::CP(SekaiAccountCP {
            user_id: user_id.to_string(),
            device_id: "device".to_string(),
            credential: "credential".to_string(),
        })
    } else {
        AccountType::Nuverse(SekaiAccountNuverse {
            user_id: user_id.to_string(),
            device_id: "device".to_string(),
            access_token: "access".to_string(),
        })
    };
    Arc::new(AccountSession::new(account))
}

fn encrypted(value: serde_json::Value) -> Vec<u8> {
    SekaiCryptor::from_hex(KEY, IV)
        .unwrap()
        .pack(&value)
        .unwrap()
}

type ProviderReply = (StatusCode, JsonValue);
type GameLoginReply = (&'static str, StatusCode);

#[derive(Clone, Default)]
struct ProviderStub {
    accounts: Arc<Mutex<HashMap<String, ProviderReply>>>,
    reads: Arc<Mutex<Vec<(String, String)>>>,
}

async fn provider_stub(
    State(stub): State<ProviderStub>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
) -> (StatusCode, axum::Json<JsonValue>) {
    assert_eq!(method, axum::http::Method::GET);
    assert_eq!(headers["authorization"], "Bearer mock-project-token");
    assert_eq!(query["group"], "sekai-api");
    let key = &query["key"];
    stub.reads
        .lock()
        .push((query["region"].clone(), key.clone()));
    let (status, value) = stub.accounts.lock().get(key).cloned().unwrap();
    (status, axum::Json(value))
}

fn provider_response(
    region: ServerRegion,
    key: &str,
    user_id: i64,
    device_id: u64,
    modified: i64,
) -> JsonValue {
    use base64::Engine;
    use sha2::{Digest, Sha256};

    let claims = json!({"sdk_open_id": user_id.to_string(), "device_id": device_id});
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    let token = base64::engine::general_purpose::STANDARD_NO_PAD
        .encode(format!("header.{claims}.signature{modified}"));
    json!({
        "region": region.as_str(), "group_name": "sekai-api", "account_key": key,
        "available": true, "access_token_invalid": false, "access_token": token,
        "access_token_exp": chrono::Utc::now().timestamp() + 600,
        "access_token_sha256": hex::encode(Sha256::digest(token.as_bytes())),
        "last_modified": modified,
    })
}

#[derive(Clone, Default)]
struct GameLoginStub {
    replies: Arc<Mutex<HashMap<String, GameLoginReply>>>,
    logins: Arc<Mutex<Vec<String>>>,
}

async fn game_login_stub(
    State(stub): State<GameLoginStub>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> AxumResponse<Body> {
    let payload = SekaiCryptor::from_hex(KEY, IV)
        .unwrap()
        .unpack_value(&body)
        .unwrap();
    let token = payload["accessToken"].as_str().unwrap();
    let (device, status) = stub.replies.lock()[token];
    assert_eq!(headers.get_all("device_id").iter().count(), 1);
    assert_eq!(headers["device_id"], device);
    assert!(headers.get("x-session-token").is_none());
    assert!(payload.get("deviceId").is_none());
    assert!(payload["userID"].is_i64());
    stub.logins.lock().push(token.to_string());
    AxumResponse::builder()
        .status(status)
        .header("content-type", "application/octet-stream")
        .body(Body::from(encrypted(
            json!({"sessionToken": "game-session"}),
        )))
        .unwrap()
}

async fn make_provider_client(
    region: ServerRegion,
    game_url: &str,
    provider_url: &str,
    keys: &[&str],
) -> (SekaiClient, std::path::PathBuf) {
    let (mut client, root) = make_client(region, game_url).await;
    let config = crate::config::ExternalAccountProviderConfig {
        base_url: provider_url.into(),
        group: "sekai-api".into(),
        token_env: "unused".into(),
        token_file: String::new(),
        account_keys: keys.iter().map(|key| key.to_string()).collect(),
        unknown_keys: Vec::new(),
    };
    client.credentials = Box::new(ProviderSource::with_provider(
        AccountProvider::with_token(region, &config, "mock-project-token").unwrap(),
        region,
        config.account_keys.clone(),
    ));
    client
        .headers
        .lock()
        .insert("Device_Id".into(), "static-device".into());
    *client.sessions.write() = client.credentials.initial_sessions();
    client.config_mut().account_provider = crate::config::AccountProviderConfig::External(config);
    (client, root)
}

#[tokio::test]
async fn provider_retains_cached_accounts_through_outage_and_ignores_stale_updates() {
    let provider = ProviderStub::default();
    let game = GameLoginStub::default();
    let (provider_url, provider_task) = spawn_app(
        Router::new()
            .route("/v1/account", axum::routing::get(provider_stub))
            .with_state(provider.clone()),
    )
    .await;
    let (game_url, game_task) = spawn_app(
        Router::new()
            .route("/api/user/auth", axum::routing::post(game_login_stub))
            .with_state(game.clone()),
    )
    .await;
    let (client, root) =
        make_provider_client(ServerRegion::Tw, &game_url, &provider_url, &["one", "two"]).await;
    let old = provider_response(ServerRegion::Tw, "one", 1, 101, 10);
    let new = provider_response(ServerRegion::Tw, "one", 1, 111, 11);
    let mut other = provider_response(ServerRegion::Tw, "two", 2, 202, 10);
    for (view, device) in [(&old, "101"), (&new, "111"), (&other, "202")] {
        game.replies.lock().insert(
            view["access_token"].as_str().unwrap().to_string(),
            (device, StatusCode::OK),
        );
    }

    provider.accounts.lock().extend([
        ("one".into(), (StatusCode::BAD_GATEWAY, JsonValue::Null)),
        ("two".into(), (StatusCode::BAD_GATEWAY, JsonValue::Null)),
    ]);
    client.init().await.unwrap();
    assert!(client.get_session().is_none());
    provider.accounts.lock().extend([
        ("one".into(), (StatusCode::OK, old.clone())),
        ("two".into(), (StatusCode::OK, other.clone())),
    ]);
    client.reload_accounts().await.unwrap();
    let mut sessions = [client.get_session().unwrap(), client.get_session().unwrap()];
    sessions.sort_by_key(|session| session.user_id());
    let [one, two] = sessions;
    assert_eq!((one.user_id().as_str(), two.user_id().as_str()), ("1", "2"));
    let (one_login, two_login) = tokio::join!(client.login(&one), client.login(&two));
    assert!(one_login.is_ok() && two_login.is_ok());

    provider
        .accounts
        .lock()
        .insert("one".into(), (StatusCode::OK, new.clone()));
    client.reload_accounts().await.unwrap();
    provider
        .accounts
        .lock()
        .insert("one".into(), (StatusCode::OK, old));
    client.reload_accounts().await.unwrap();
    other["available"] = json!(false);
    provider
        .accounts
        .lock()
        .insert("two".into(), (StatusCode::OK, other));
    client.reload_accounts().await.unwrap();
    assert!(Arc::ptr_eq(&client.get_session().unwrap(), &one));
    assert!(two.get_session_token().is_none());

    provider
        .accounts
        .lock()
        .insert("one".into(), (StatusCode::BAD_GATEWAY, JsonValue::Null));
    client.reload_accounts().await.unwrap();
    let reads_before_login = provider.reads.lock().len();
    client.login(&one).await.unwrap();
    assert_eq!(provider.reads.lock().len(), reads_before_login);
    assert_eq!(
        game.logins.lock().last().unwrap(),
        new["access_token"].as_str().unwrap()
    );
    assert!(provider
        .reads
        .lock()
        .iter()
        .all(|(region, _)| region == "tw"));
    provider_task.abort();
    game_task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn provider_login_retries_only_a_different_fingerprint_and_backs_off_403_500() {
    let provider = ProviderStub::default();
    let game = GameLoginStub::default();
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let counted_refresh_calls = refresh_calls.clone();
    let (provider_url, provider_task) = spawn_app(
        Router::new()
            .route("/v1/account", axum::routing::get(provider_stub))
            .route(
                "/v1/account/refresh",
                axum::routing::post(move || async move {
                    counted_refresh_calls.fetch_add(1, Ordering::Relaxed);
                    StatusCode::INTERNAL_SERVER_ERROR
                }),
            )
            .with_state(provider.clone()),
    )
    .await;
    let (game_url, game_task) = spawn_app(
        Router::new()
            .route("/api/user/auth", axum::routing::post(game_login_stub))
            .with_state(game.clone()),
    )
    .await;
    let (client, root) =
        make_provider_client(ServerRegion::Kr, &game_url, &provider_url, &["one", "two"]).await;
    let old = provider_response(ServerRegion::Kr, "one", 1, 101, 10);
    let new = provider_response(ServerRegion::Kr, "one", 1, 111, 11);
    let broken = provider_response(ServerRegion::Kr, "two", 2, 202, 10);
    for (view, device, status) in [
        (&old, "101", StatusCode::INTERNAL_SERVER_ERROR),
        (&new, "111", StatusCode::OK),
        (&broken, "202", StatusCode::FORBIDDEN),
    ] {
        game.replies.lock().insert(
            view["access_token"].as_str().unwrap().to_string(),
            (device, status),
        );
    }
    provider.accounts.lock().extend([
        ("one".into(), (StatusCode::OK, old)),
        ("two".into(), (StatusCode::OK, broken)),
    ]);
    client.init().await.unwrap();
    let one = client.get_session().unwrap();
    let two = client.get_session().unwrap();
    provider
        .accounts
        .lock()
        .insert("one".into(), (StatusCode::OK, new));
    client.login(&one).await.unwrap();
    assert!(matches!(
        client.login(&two).await,
        Err(AppError::InvalidHttpStatus(403))
    ));
    assert!(matches!(
        client.login(&two).await,
        Err(AppError::NoAccountError)
    ));
    assert!(Arc::ptr_eq(&client.get_session().unwrap(), &one));
    assert_eq!(game.logins.lock().len(), 3);
    assert_eq!(refresh_calls.load(Ordering::Relaxed), 0);
    let mut reads = provider.reads.lock().clone();
    reads.sort();
    assert_eq!(
        reads,
        [
            ("kr".into(), "one".into()),
            ("kr".into(), "one".into()),
            ("kr".into(), "two".into()),
            ("kr".into(), "two".into())
        ]
    );
    provider_task.abort();
    game_task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A version check whose Provider credential is rejected (403/500) and
// whose re-read brings the same fingerprint defers the account like a
// serving login does: nobody sends that credential again for a poll
// interval, neither serving traffic nor the next check.
#[tokio::test]
async fn version_check_defers_a_rejected_provider_account() {
    let provider = ProviderStub::default();
    let game = GameLoginStub::default();
    let (provider_url, provider_task) = spawn_app(
        Router::new()
            .route("/v1/account", axum::routing::get(provider_stub))
            .with_state(provider.clone()),
    )
    .await;
    let (game_url, game_task) = spawn_app(
        Router::new()
            .route("/api/user/auth", axum::routing::post(game_login_stub))
            .with_state(game.clone()),
    )
    .await;
    let (client, root) =
        make_provider_client(ServerRegion::Tw, &game_url, &provider_url, &["one"]).await;
    let view = provider_response(ServerRegion::Tw, "one", 1, 101, 10);
    game.replies.lock().insert(
        view["access_token"].as_str().unwrap().to_string(),
        ("101", StatusCode::FORBIDDEN),
    );
    provider
        .accounts
        .lock()
        .insert("one".into(), (StatusCode::OK, view));
    client.init().await.unwrap();
    let session = client.get_session().unwrap();
    let reads = provider.reads.lock().len();
    {
        let api = session.lock_api().await;
        assert!(matches!(
            client.probe_login_locked(&api).await,
            Err(AppError::InvalidHttpStatus(403))
        ));
    }
    assert_eq!(game.logins.lock().len(), 1);
    assert_eq!(provider.reads.lock().len(), reads + 1, "credential re-read");
    assert!(!client.egress.is_gated(), "a version check never gates");

    assert!(client.get_session().is_none(), "the account sits out");
    assert!(matches!(
        client.login(&session).await,
        Err(AppError::NoAccountError)
    ));
    {
        let api = session.lock_api().await;
        assert!(client.probe_login_locked(&api).await.is_err());
    }
    assert_eq!(game.logins.lock().len(), 1, "no second login within 60 s");
    assert_eq!(provider.reads.lock().len(), reads + 1);
    provider_task.abort();
    game_task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn provider_login_tries_standby_and_a_rejected_probe_preserves_that_session() {
    let region = ServerRegion::Kr;
    let provider = ProviderStub::default();
    let primary = GameLoginStub::default();
    let standby = GameLoginStub::default();
    let view = provider_response(region, "one", 1, 101, 10);
    let token = view["access_token"].as_str().unwrap();
    primary
        .replies
        .lock()
        .insert(token.into(), ("101", StatusCode::FORBIDDEN));
    standby
        .replies
        .lock()
        .insert(token.into(), ("101", StatusCode::OK));
    provider
        .accounts
        .lock()
        .insert("one".into(), (StatusCode::OK, view));
    let (provider_url, provider_task) = spawn_app(
        Router::new()
            .route("/v1/account", axum::routing::get(provider_stub))
            .with_state(provider.clone()),
    )
    .await;
    let (primary_url, primary_task) = spawn_app(
        Router::new()
            .route("/api/user/auth", axum::routing::post(game_login_stub))
            .with_state(primary.clone()),
    )
    .await;
    let (standby_url, standby_task) = spawn_app(
        Router::new()
            .route("/api/user/auth", axum::routing::post(game_login_stub))
            .with_state(standby.clone()),
    )
    .await;
    let (mut client, root) =
        make_provider_client(region, "http://game.test", &provider_url, &["one"]).await;
    let primary_http = SekaiClient::build_egress_http_client(&primary_url).unwrap();
    client.egress = Arc::new(EgressPool::new(
        region,
        vec![
            EgressRoute {
                name: "primary".into(),
                client: primary_http.clone(),
            },
            EgressRoute {
                name: "standby".into(),
                client: SekaiClient::build_egress_http_client(&standby_url).unwrap(),
            },
        ],
        crate::config::EgressFailback::Auto,
    ));
    client.init().await.unwrap();
    let session = client.get_session().unwrap();
    client.login(&session).await.unwrap();
    assert_eq!(client.egress.active_name(), "standby");
    assert_eq!(primary.logins.lock().len(), 1);
    assert_eq!(standby.logins.lock().len(), 1);
    assert_eq!(session.get_session_token().as_deref(), Some("game-session"));

    let api = session.lock_api().await;
    let primary_route = EgressRoute {
        name: "primary".into(),
        client: primary_http.clone(),
    };
    let probe = client
        .login_via(
            &api,
            &primary_route,
            None,
            crate::telemetry::LoginPurpose::EgressProbe,
        )
        .await;
    assert!(matches!(probe, Err(AppError::InvalidHttpStatus(403))));
    assert_eq!(session.get_session_token().as_deref(), Some("game-session"));
    assert!(!session.needs_login_on(client.egress.epoch()));
    assert_eq!(client.session_count(), 1);
    assert_eq!(provider.reads.lock().len(), 2);
    provider_task.abort();
    primary_task.abort();
    standby_task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn provider_cn_account_uses_its_device_header_for_login_metadata_and_game_calls() {
    let provider = ProviderStub::default();
    let game = GameLoginStub::default();
    let region = ServerRegion::Cn;
    let view = provider_response(region, "cn-account", 3, 303, 10);
    game.replies.lock().insert(
        view["access_token"].as_str().unwrap().into(),
        ("303", StatusCode::OK),
    );
    provider
        .accounts
        .lock()
        .insert("cn-account".into(), (StatusCode::OK, view));
    let (provider_url, provider_task) = spawn_app(
        Router::new()
            .route("/v1/account", axum::routing::get(provider_stub))
            .with_state(provider.clone()),
    )
    .await;
    let (game_url, game_task) = spawn_app(Router::new()
            .route("/api/user/auth", axum::routing::post(game_login_stub))
            .route("/api/user/3/login", axum::routing::post(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers.get_all("device_id").iter().count(), 1);
                assert_eq!(headers["device_id"], "303");
                assert_eq!(headers["x-session-token"], "game-session");
                ([("content-type", "application/octet-stream")], encrypted(json!({"dataVersion": "data", "assetVersion": "asset", "cdnVersion": 5})))
            }))
            .route("/api/user/3/profile", axum::routing::get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers.get_all("device_id").iter().count(), 1);
                assert_eq!(headers["device_id"], "303");
                assert_eq!(headers["x-session-token"], "game-session");
                ([("content-type", "application/octet-stream")], encrypted(json!({"profile": true})))
            }))
            .with_state(game)).await;
    let (mut client, root) =
        make_provider_client(region, &game_url, &provider_url, &["cn-account"]).await;
    client.config_mut().account_sync.receive = true;
    assert_eq!(client.session_count(), 0);
    client.init().await.unwrap();
    assert_eq!(client.session_count(), 1);
    assert_eq!(client.export_accounts().unwrap(), (Vec::new(), None));
    assert!(matches!(
        client.import_accounts(&[], true).await,
        Err(AppError::Forbidden(_))
    ));
    let (profile, status) = client
        .get_game_api("/user/{userId}/profile", None)
        .await
        .unwrap();
    assert_eq!((profile, status), (json!({"profile": true}), 200));
    let session = client.get_session().unwrap();
    let api = session.lock_api().await;
    let login = client
        .login_locked(&api, LoginCause::Relogin)
        .await
        .unwrap();
    let metadata = client
        .resolve_login_version_metadata(&api, login)
        .await
        .unwrap();
    assert_eq!(metadata.cdn_version, 5);
    assert_eq!(*provider.reads.lock(), [("cn".into(), "cn-account".into())]);
    provider_task.abort();
    game_task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A Provider account's login before first use that is refused with 426
// re-reads the version file, logs in again and adopts the versions like
// a game call's 426 recovery (a CN login carries none, so from the
// login metadata). It used to put only the login's (absent) versions in
// the headers, so the call itself ran into a 426 and relogged in again.
#[tokio::test]
async fn a_provider_first_login_refused_with_426_adopts_the_new_versions() {
    let provider = ProviderStub::default();
    let region = ServerRegion::Cn;
    let view = provider_response(region, "cn-account", 3, 303, 10);
    provider
        .accounts
        .lock()
        .insert("cn-account".into(), (StatusCode::OK, view));
    let (provider_url, provider_task) = spawn_app(
        Router::new()
            .route("/v1/account", axum::routing::get(provider_stub))
            .with_state(provider.clone()),
    )
    .await;
    let game = spawn_version_check_game(json!({}), "meta-data").await;
    let (client, root) =
        make_provider_client(region, &game.url, &provider_url, &["cn-account"]).await;
    client.init().await.unwrap();
    assert_eq!(game.logins(), 0, "a Provider account logs in on use");

    game.statuses.lock().push_back(426);
    let (value, status) = client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!((status, &value["result"]), (200, &json!("ok")));
    assert_eq!((game.logins(), game.metadata_reads()), (2, 1));
    assert_eq!(client.wire_header("X-Data-Version").unwrap(), "meta-data");
    assert!(!client.egress.is_gated());
    provider_task.abort();
    game.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A game call's span names the region and the endpoint kind; the game path
// (which holds the player id) is never a span field.
#[tokio::test]
async fn game_call_spans_carry_the_endpoint_kind_not_the_path() {
    let (client, root) = make_client(ServerRegion::Jp, "http://127.0.0.1:1").await;
    let capture = crate::test_support::SpanCapture::default();
    {
        let _guard = capture.install();
        let result = client
            .get_game_api("/user/{userId}/123456789/profile", None)
            .await;
        assert!(matches!(result, Err(AppError::NoClientAvailable)));
        let result = client
            .post_game_api_body("/user/{userId}/123456789/thing", &json!({}), None)
            .await;
        assert!(matches!(result, Err(AppError::NoClientAvailable)));
    }
    let spans = capture.spans();
    let get = spans.iter().find(|s| s.name == "get_game_api").unwrap();
    assert_eq!(get.field("region"), Some("Jp"));
    assert_eq!(get.field("endpoint"), Some("profile"));
    let post = spans
        .iter()
        .find(|s| s.name == "post_game_api_body")
        .unwrap();
    assert_eq!(post.field("endpoint"), Some("other"));
    for span in &spans {
        assert!(span.field("path").is_none(), "{span:?}");
        for (name, value) in &span.fields {
            assert!(!value.contains("123456789"), "{name}={value}");
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn public_housing_images_need_no_session_and_preserve_failures() {
    for status in [200, 404, 503] {
        let (url, server) = spawn_server(StaticResponse {
            status,
            content_type: "image/png",
            body: vec![1, 2, 3],
            session_token: None,
        })
        .await;
        let (client, root) = make_client(ServerRegion::Cn, &url).await;
        // No accounts have been added, so authenticated image loading would fail.
        let result = client.fetch_public_housing_thumbnail(&url).await;
        if status == 200 {
            assert_eq!(result.unwrap(), vec![1, 2, 3]);
        } else {
            assert!(matches!(result,Err(AppError::Unknown{status:actual,..}) if actual == status));
        }
        assert!(client
            .get_nuverse_housing_thumbnail("../../private")
            .await
            .is_err());
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
    let (client, root) = make_client(ServerRegion::Jp, "http://127.0.0.1:1").await;
    assert!(client
        .get_nuverse_housing_thumbnail("invalid")
        .await
        .is_err());
    assert!(client
        .fetch_public_housing_thumbnail("http://127.0.0.1:1")
        .await
        .is_err());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn constructs_initializes_and_refreshes_client_state() {
    assert!(SekaiClient::build_http_client(Some("://bad proxy")).is_err());
    assert!(SekaiClient::load_nuverse_schema_store("/missing/schema.json").is_err());

    let (client, root) = make_client(ServerRegion::Cn, "http://127.0.0.1:1").await;
    assert_eq!(client.region, ServerRegion::Cn);
    assert_eq!(client.headers.lock().get("X-Test").unwrap(), "yes");
    client.init().await.unwrap();
    assert_eq!(client.version().app_version, "6.0.2");
    assert_eq!(client.wire_header("X-App-Version").unwrap(), "6.0.2");

    std::fs::write(
        &client.config().version_path,
        r#"{"appVersion":"6.1.9","appHash":"h2","dataVersion":"d2","assetVersion":"a2"}"#,
    )
    .unwrap();
    // By default the version file's patch release is sent as is.
    client.refresh_version().await.unwrap();
    assert_eq!(client.wire_header("X-App-Version").unwrap(), "6.1.9");
    assert_eq!(client.version().app_version, "6.1.9");
    // The opt-in pin cuts it to major.minor.0 (a region's version state
    // takes the pin from its config).
    let mut pinned_config = client.config().clone();
    pinned_config.pin_app_version_patch_to_zero = true;
    let pinned = SekaiClient::new(
        ServerRegion::Cn,
        pinned_config,
        None,
        None,
        SekaiClient::build_http_client(None).unwrap(),
        None,
    )
    .await
    .unwrap();
    pinned.refresh_version().await.unwrap();
    assert_eq!(pinned.wire_header("X-App-Version").unwrap(), "6.1.0");
    assert_eq!(pinned.version().app_version, "6.1.0");
    client.refresh_cookies().await.unwrap();
    Arc::new(client).start_file_watcher().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn parses_account_files_and_preserves_pool_on_all_invalid_files() {
    let (cp, cp_root) = make_client(ServerRegion::En, "http://127.0.0.1:1").await;
    std::fs::write(
            cp_root.join("accounts/accounts.json"),
            r#"[{"userId":"10","credential":"bad"},{"userId":11,"deviceId":"d","credential":"bad"},null]"#,
        )
        .unwrap();
    std::fs::write(cp_root.join("accounts/ignored.txt"), "ignored").unwrap();
    let (accounts, count) = AccountFiles::new(ServerRegion::En, &cp.config().account_dir)
        .parse(None)
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(accounts.len(), 2);
    assert!(matches!(accounts[0], AccountType::CP(_)));

    let (nuverse, nuverse_root) = make_client(ServerRegion::Tw, "http://127.0.0.1:1").await;
    std::fs::write(
        nuverse_root.join("accounts/account.json"),
        r#"{"userId":12,"deviceId":null,"accessToken":"bad"}"#,
    )
    .unwrap();
    let (accounts, count) = AccountFiles::new(ServerRegion::Tw, &nuverse.config().account_dir)
        .parse(None)
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(accounts.len(), 1);
    assert!(matches!(accounts[0], AccountType::Nuverse(_)));

    let retained = session(ServerRegion::Tw, "99");
    nuverse.sessions.write().push(retained.clone());
    std::fs::write(nuverse_root.join("accounts/account.json"), "invalid").unwrap();
    nuverse.reload_accounts().await.unwrap();
    assert_eq!(nuverse.get_session().unwrap().user_id(), "99");

    std::fs::remove_dir_all(cp_root).unwrap();
    std::fs::remove_dir_all(nuverse_root).unwrap();
}

#[test]
fn classifies_login_failure_transience() {
    // Transient: the route to the game server is at fault, keep the account.
    for e in [
        AppError::NetworkError("refused".into()),
        AppError::InvalidHttpStatus(502),
        AppError::UnderMaintenance,
        AppError::UpgradeRequired,
        AppError::CookieExpired,
    ] {
        assert!(login_failure_is_transient(&e), "{e:?} should be kept");
    }
    // Account-level: likely bad credentials or data, drop as before.
    for e in [
        AppError::SessionError,
        AppError::ParseError("x".into()),
        AppError::Unknown {
            status: 400,
            body: String::new(),
        },
    ] {
        assert!(!login_failure_is_transient(&e), "{e:?} should be dropped");
    }
}

// A reload while the upstream is unreachable must not empty the session
// pool: the account is kept without a token and relogins lazily, so the
// node recovers on its own once the line is back instead of serving
// NoClientAvailable until the next account-file change or a restart.
#[tokio::test]
async fn reload_keeps_accounts_when_login_fails_transiently() {
    let (client, root) = make_client(ServerRegion::Tw, "http://127.0.0.1:1").await;
    std::fs::write(
        root.join("accounts/account.json"),
        r#"{"userId":12,"deviceId":"d","accessToken":"bad"}"#,
    )
    .unwrap();
    client.reload_accounts().await.unwrap();
    let session = client.get_session().expect("session kept despite outage");
    assert_eq!(session.user_id(), "12");
    assert_eq!(session.get_session_token(), None);
    std::fs::remove_dir_all(root).unwrap();
}

/// A scripted game endpoint. Used directly as `api_url`, or as an egress
/// route: reqwest sends plain-HTTP requests for a proxied URL to the proxy
/// in absolute form, so the same handler stands in for "the game as seen
/// through this route".
struct Route {
    url: String,
    login_status: Arc<AtomicU16>,
    api_status: Arc<AtomicU16>,
    logins: Arc<AtomicUsize>,
    /// CP user ids whose login is rejected with 403 whatever `login_status` says.
    rejected_users: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Route {
    fn logins(&self) -> usize {
        self.logins.load(Ordering::SeqCst)
    }

    fn set_login_status(&self, status: u16) {
        self.login_status.store(status, Ordering::SeqCst);
    }

    fn set_api_status(&self, status: u16) {
        self.api_status.store(status, Ordering::SeqCst);
    }
}

fn scripted(status: u16, ok_body: serde_json::Value) -> AxumResponse<Body> {
    let body = if status == 200 {
        encrypted(ok_body)
    } else {
        vec![0]
    };
    AxumResponse::builder()
        .status(status)
        .header("content-type", "application/octet-stream")
        .body(Body::from(body))
        .unwrap()
}

async fn spawn_route(login_status: u16, api_status: u16) -> Route {
    let login_status = Arc::new(AtomicU16::new(login_status));
    let api_status = Arc::new(AtomicU16::new(api_status));
    let logins = Arc::new(AtomicUsize::new(0));
    let rejected_users = Arc::new(Mutex::new(Vec::<String>::new()));
    let app = {
        let (login_status, api_status, logins, rejected_users) = (
            login_status.clone(),
            api_status.clone(),
            logins.clone(),
            rejected_users.clone(),
        );
        Router::new().fallback(move |uri: axum::http::Uri| {
            let path = uri.path().to_string();
            let response = if path.ends_with("/auth") {
                logins.fetch_add(1, Ordering::SeqCst);
                let rejected = rejected_users
                    .lock()
                    .iter()
                    .any(|user| path.contains(&format!("/user/{user}/")));
                let status = if rejected {
                    403
                } else {
                    login_status.load(Ordering::SeqCst)
                };
                scripted(status, json!({"sessionToken": "token"}))
            } else {
                scripted(api_status.load(Ordering::SeqCst), json!({"result": "ok"}))
            };
            async move { response }
        })
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Route {
        url: format!("http://{address}"),
        login_status,
        api_status,
        logins,
        rejected_users,
        task,
    }
}

/// An EN client whose game host is only reachable through the given
/// egress routes (name, proxy URL), in preference order.
async fn make_egress_client(routes: &[(&str, &str)]) -> (SekaiClient, std::path::PathBuf) {
    let root = temp_dir("egress");
    let mut config = config("http://game.test", &root);
    config.egress = routes
        .iter()
        .map(|(name, url)| crate::config::EgressConfig {
            name: name.to_string(),
            url: Some(url.to_string()),
        })
        .collect();
    let client = SekaiClient::new(
        ServerRegion::En,
        config,
        None,
        None,
        SekaiClient::build_http_client(None).unwrap(),
        None,
    )
    .await
    .unwrap();
    (client, root)
}

fn write_accounts(root: &Path, user_ids: &[&str]) {
    for user_id in user_ids {
        std::fs::write(
            root.join(format!("accounts/{user_id}.json")),
            format!(r#"{{"userId":"{user_id}","deviceId":"d","credential":"c"}}"#),
        )
        .unwrap();
    }
}

const PROFILE: &str = "/user/{userId}/profile";

// An account the game rejects (403 -> SessionError) while another one logs
// in is dropped: keeping it in rotation would fail requests the healthy
// account could serve.
#[tokio::test]
async fn reload_drops_only_accounts_that_fail_on_their_own() {
    let game = spawn_route(200, 200).await;
    game.rejected_users.lock().push("11".to_string());
    let (client, root) = make_client(ServerRegion::En, &game.url).await;
    write_accounts(&root, &["10", "11"]);
    client.reload_accounts().await.unwrap();
    assert_eq!(client.session_count(), 1);
    assert_eq!(client.get_session().unwrap().user_id(), "10");
    assert!(!client.egress.is_gated());
    game.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// When every login is rejected the cause is the route or the app identity
// (a blocked egress IP answers 403 for all accounts), not the accounts:
// the pool must survive and heal on its own once logins work again.
#[tokio::test]
async fn reload_keeps_every_account_when_all_logins_are_rejected() {
    let game = spawn_route(403, 200).await;
    let (client, root) = make_client(ServerRegion::En, &game.url).await;
    write_accounts(&root, &["10", "11"]);
    client.reload_accounts().await.unwrap();
    assert_eq!(client.session_count(), 2);
    assert!(client.get_session().unwrap().needs_login());
    assert!(
        client.egress.is_gated(),
        "uniform rejection closes the gate"
    );
    let logins_while_blocked = game.logins();
    assert_eq!(logins_while_blocked, 2);

    // Requests fail fast behind the gate instead of logging in again.
    assert!(matches!(
        client.get_game_api(PROFILE, None).await,
        Err(AppError::SessionError)
    ));
    assert_eq!(game.logins(), logins_while_blocked);

    game.set_login_status(200);
    client.egress.expire_timers_for_test();
    let (value, status) = client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!((status, &value["result"]), (200, &json!("ok")));
    assert!(!client.egress.is_gated());
    assert_eq!(game.logins(), logins_while_blocked + 1);
    game.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

/// The pool's sessions by user id.
fn sessions_by_user(client: &SekaiClient) -> HashMap<String, Arc<AccountSession>> {
    client
        .sessions
        .read()
        .iter()
        .map(|session| (session.user_id(), session.clone()))
        .collect()
}

// A reload keeps the session of every unchanged account as it is (token
// and all) and logs in only new and changed accounts: rereading the
// account directory must not log every account in again.
#[tokio::test]
async fn a_reload_keeps_unchanged_sessions_and_logs_in_only_what_changed() {
    let game = spawn_route(200, 200).await;
    let (client, root) = make_client(ServerRegion::En, &game.url).await;
    write_accounts(&root, &["10", "11"]);
    client.reload_accounts().await.unwrap();
    assert_eq!(game.logins(), 2);
    let before = sessions_by_user(&client);

    client.reload_accounts().await.unwrap();
    assert_eq!(game.logins(), 2, "an unchanged set logs nothing in");
    let after = sessions_by_user(&client);
    assert_eq!(after.len(), 2);
    for (user, session) in &after {
        assert!(Arc::ptr_eq(session, &before[user]), "#{user} kept");
        assert_eq!(session.get_session_token().as_deref(), Some("token"));
    }
    // An unchanged set with nothing to log in leaves the gate's verdict
    // alone; a changed set (below) resets it.
    let epoch = client.egress.epoch();
    for session in after.values() {
        client
            .egress
            .note_futile(epoch, session.key(), &AppError::SessionError, 2);
    }
    assert!(client.egress.is_gated());
    client.reload_accounts().await.unwrap();
    assert!(
        client.egress.is_gated(),
        "an unchanged set keeps the verdict"
    );

    // 10 removed, 11's credential changed, 12 added.
    std::fs::remove_file(root.join("accounts/10.json")).unwrap();
    std::fs::write(
        root.join("accounts/11.json"),
        r#"{"userId":"11","deviceId":"d","credential":"changed"}"#,
    )
    .unwrap();
    write_accounts(&root, &["12"]);
    client.reload_accounts().await.unwrap();
    assert!(!client.egress.is_gated(), "a changed set resets the gate");
    assert_eq!(game.logins(), 4, "the changed and the new account");
    let changed = sessions_by_user(&client);
    let mut users: Vec<&String> = changed.keys().collect();
    users.sort();
    assert_eq!(users, ["11", "12"]);
    assert!(!Arc::ptr_eq(&changed["11"], &before["11"]));
    game.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A kept session without a usable login (kept for lazy relogin after a
// transient failure) logs in at the next reload, as every account did.
#[tokio::test]
async fn a_reload_logs_in_kept_sessions_that_lost_their_login() {
    let game = spawn_route(502, 200).await;
    let (client, root) = make_client(ServerRegion::En, &game.url).await;
    write_accounts(&root, &["10"]);
    client.reload_accounts().await.unwrap();
    let session = client.get_session().unwrap();
    assert!(session.needs_login(), "kept for lazy relogin");
    assert_eq!(game.logins(), 1);

    game.set_login_status(200);
    client.reload_accounts().await.unwrap();
    assert_eq!(game.logins(), 2);
    assert!(Arc::ptr_eq(&client.get_session().unwrap(), &session));
    assert!(!session.needs_login_on(client.egress.epoch()));
    client.reload_accounts().await.unwrap();
    assert_eq!(game.logins(), 2);
    game.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// The drop rule needs another account's login to tell an account's own
// failure from a blocked route. When only new accounts log in at a
// reload, a kept session logs in again as that witness: a bad new
// account is dropped while logins work, and kept while nothing does.
#[tokio::test]
async fn a_reload_judges_new_accounts_against_a_kept_one() {
    let game = spawn_route(200, 200).await;
    let (client, root) = make_client(ServerRegion::En, &game.url).await;
    write_accounts(&root, &["10"]);
    client.reload_accounts().await.unwrap();
    let kept = client.get_session().unwrap();
    assert_eq!(game.logins(), 1);

    // 11 is rejected on its own: 10 logs in again and 11 is dropped.
    game.rejected_users.lock().push("11".to_string());
    write_accounts(&root, &["11"]);
    client.reload_accounts().await.unwrap();
    assert_eq!(game.logins(), 3, "11, then 10 as the witness");
    let pool = sessions_by_user(&client);
    assert_eq!(pool.len(), 1);
    assert!(Arc::ptr_eq(&pool["10"], &kept));
    assert!(!kept.needs_login());

    // Every login is refused: nothing is anyone's own fault, all stay.
    // The two refusals close the gate, so no witness is tried (behind a
    // closed gate it could not decide anything): 10 keeps its login.
    game.set_login_status(403);
    write_accounts(&root, &["12"]);
    let logins = game.logins();
    client.reload_accounts().await.unwrap();
    assert_eq!(game.logins(), logins + 2, "11 and 12, no witness");
    assert!(client.egress.is_gated());
    let pool = sessions_by_user(&client);
    let mut users: Vec<&String> = pool.keys().collect();
    users.sort();
    assert_eq!(users, ["10", "11", "12"]);
    assert!(Arc::ptr_eq(&pool["10"], &kept));
    assert!(!kept.needs_login());
    game.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

/// A game host that logs every account in while `up`. Down, it answers
/// a login of `rejected` with 403 and drops every other connection
/// without a response (a network error, which closes no gate). Counts
/// login requests.
async fn spawn_flaky_login_host(
    rejected: &'static str,
) -> (
    String,
    Arc<std::sync::atomic::AtomicBool>,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::AtomicBool;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let up = Arc::new(AtomicBool::new(true));
    let logins = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = {
        let (up, logins) = (up.clone(), logins.clone());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (up, logins) = (up.clone(), logins.clone());
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 4096];
                    let head_end = loop {
                        if let Some(at) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buf[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&request[..head_end]).to_lowercase();
                    let body_len: usize = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse().ok())
                        .unwrap_or(0);
                    // Read the whole body: closing on unread data resets
                    // the connection before the client reads the answer.
                    while request.len() < head_end + body_len {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buf[..n]),
                        }
                    }
                    let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                    if path.contains("/auth") {
                        logins.fetch_add(1, Ordering::SeqCst);
                    }
                    let (status, body) = if up.load(Ordering::SeqCst) {
                        (200, encrypted(json!({"sessionToken": "token"})))
                    } else if path.contains(&format!("/user/{rejected}/")) {
                        (403, vec![0])
                    } else {
                        return;
                    };
                    let head = format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        })
    };
    (url, up, logins, task)
}

// A witness stops at its first transient failure: it cannot decide the
// rule, and logging every kept account in one at a time behind it would
// hold the reload for a request timeout each. The open decision keeps
// every account.
#[tokio::test]
async fn a_transient_witness_failure_ends_the_witnesses() {
    let (url, up, logins, task) = spawn_flaky_login_host("12").await;
    let (client, root) = make_client(ServerRegion::En, &url).await;
    write_accounts(&root, &["10", "11", "13"]);
    client.reload_accounts().await.unwrap();
    assert_eq!(logins.load(Ordering::SeqCst), 3);

    // 12 is rejected on its own; the kept accounts' logins get no answer.
    up.store(false, Ordering::SeqCst);
    write_accounts(&root, &["12"]);
    client.reload_accounts().await.unwrap();
    assert_eq!(logins.load(Ordering::SeqCst), 5, "12, then one witness");
    assert!(!client.egress.is_gated(), "a network error closes no gate");
    let pool = sessions_by_user(&client);
    let mut users: Vec<&String> = pool.keys().collect();
    users.sort();
    assert_eq!(users, ["10", "11", "12", "13"], "nothing is dropped");
    task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A witness login can move the region to a standby route (its failure
// completes the streak, the standby accepts it). The failures seen on
// the route just left are retried on the new one before anything is
// judged: an account rejected only by the blocked primary stays.
#[tokio::test]
async fn failures_before_a_witness_switch_are_retried_on_the_new_route() {
    let primary = spawn_route(200, 200).await;
    let standby = spawn_route(200, 200).await;
    let (client, root) =
        make_egress_client(&[("primary", &primary.url), ("standby", &standby.url)]).await;
    write_accounts(&root, &["10"]);
    client.reload_accounts().await.unwrap();
    assert_eq!(primary.logins(), 1);

    // The primary's IP is banned: every login there is a 403.
    primary.set_login_status(403);
    write_accounts(&root, &["12"]);
    client.reload_accounts().await.unwrap();
    assert_eq!(client.egress.active_name(), "standby");
    assert_eq!(
        (primary.logins(), standby.logins()),
        (3, 2),
        "12 and the witness 10 on the primary; 10's probe and 12's retry on the standby"
    );
    let pool = sessions_by_user(&client);
    let mut users: Vec<&String> = pool.keys().collect();
    users.sort();
    assert_eq!(users, ["10", "12"], "no account is lost");
    let epoch = client.egress.epoch();
    assert!(pool.values().all(|session| !session.needs_login_on(epoch)));
    primary.task.abort();
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// Each region gets its accounts from the source its config names, and
// the source decides what the client used to branch on.
#[tokio::test]
async fn credential_sources_follow_the_region_config() {
    let root = temp_dir("sources");
    let local = config("http://127.0.0.1:1", &root);
    let mut pushed = local.clone();
    pushed.account_sync.receive = true;
    let provider_config = crate::config::ExternalAccountProviderConfig {
        base_url: "http://127.0.0.1:1".into(),
        group: "sekai-api".into(),
        token_env: "unused".into(),
        token_file: String::new(),
        account_keys: vec!["one".into(), "two".into()],
        unknown_keys: Vec::new(),
    };

    let local = credentials::for_server(ServerRegion::Tw, &local).unwrap();
    let pushed = credentials::for_server(ServerRegion::Tw, &pushed).unwrap();
    // `for_server` reads the provider token from the environment; the
    // source is built from its parts here so no test sets a variable.
    let provider: Box<dyn CredentialSource> = Box::new(ProviderSource::with_provider(
        AccountProvider::with_token(ServerRegion::Tw, &provider_config, "token").unwrap(),
        ServerRegion::Tw,
        provider_config.account_keys.clone(),
    ));
    // A CP region never takes an external provider.
    assert!(matches!(
        AccountProvider::with_token(ServerRegion::Jp, &provider_config, "token"),
        Err(AppError::InvalidServerRegion(_))
    ));
    // `receive` has no effect on a provider region: never a standby.
    let mut provider_standby = config("http://127.0.0.1:1", &root);
    provider_standby.account_sync.receive = true;
    provider_standby.account_provider =
        crate::config::AccountProviderConfig::External(provider_config.clone());
    assert!(!provider_standby.is_standby());

    let kinds = [local.kind(), pushed.kind(), provider.kind()];
    assert_eq!(
        kinds,
        [
            CredentialKind::Local,
            CredentialKind::Pushed,
            CredentialKind::Provider
        ]
    );
    let at_load = [&local, &pushed, &provider].map(|source| source.logs_in_at_load());
    assert_eq!(
        at_load,
        [true, false, false],
        "a standby never logs in at load"
    );
    let photo_recovery = [&local, &pushed, &provider].map(|source| source.recovers_photo_reads());
    assert_eq!(photo_recovery, [false, false, true]);
    let first_use = [&local, &pushed, &provider].map(|source| source.first_use());
    assert_eq!(
        first_use,
        [
            FirstUse::LoginLock,
            FirstUse::LoginLock,
            FirstUse::UnderApiLock
        ]
    );
    assert_eq!(local.updates(), Updates::WatchDirectory);
    assert_eq!(pushed.updates(), Updates::WatchDirectory);
    assert_eq!(
        provider.updates(),
        Updates::Poll(super::super::account_provider::POLL_INTERVAL)
    );
    assert!(local.initial_sessions().is_empty());
    let keyed = provider.initial_sessions();
    assert_eq!(keyed.len(), 2);
    assert!(keyed.iter().all(|session| session.needs_login()));

    for status in [403, 500] {
        let error = AppError::InvalidHttpStatus(status);
        assert_eq!(local.classify_login_failure(&error), LoginFailure::Route);
        assert_eq!(pushed.classify_login_failure(&error), LoginFailure::Route);
        assert_eq!(
            provider.classify_login_failure(&error),
            LoginFailure::Credential
        );
    }
    for error in [AppError::InvalidHttpStatus(502), AppError::SessionError] {
        assert_eq!(provider.classify_login_failure(&error), LoginFailure::Route);
    }

    // File accounts log in with their own payload and no device id, and
    // their calls carry nothing extra; a Provider session needs its live
    // token and credential.
    let file_session = session(ServerRegion::Tw, "5");
    let login = local.login_credential(&file_session).unwrap();
    assert_eq!(login.payload, file_session.dump_account().unwrap());
    assert!(login.device_id.is_none());
    assert_eq!(login.style, LoginStyle::Session);
    assert_eq!(local.decorate_call(&file_session, 0, None).unwrap(), None);
    assert!(matches!(
        provider.login_credential(&keyed[0]),
        Err(AppError::NoAccountError)
    ));
    assert!(matches!(
        provider.decorate_call(&keyed[0], 0, Some("token")),
        Err(AppError::SessionError)
    ));

    // Only a standby takes pushed sets; a provider has no files to push.
    assert!(matches!(
        local.import(&[], true).await,
        Err(AppError::Forbidden(_))
    ));
    assert!(matches!(
        provider.import(&[], true).await,
        Err(AppError::Forbidden(_))
    ));
    assert!(!pushed.import(&[], true).await.unwrap());
    assert_eq!(provider.export().unwrap(), (Vec::new(), None));
    std::fs::remove_dir_all(root).unwrap();
}

// A MySekai photo read on file accounts is one call, as it always was:
// a 403 is not recovered with a relogin (on the standby that would
// displace the master's session of the account). Only a Provider source
// recovers photo reads.
#[tokio::test]
async fn nuverse_mysekai_images_on_file_accounts_are_not_recovered() {
    let photo_reads = Arc::new(AtomicUsize::new(0));
    let logins = Arc::new(AtomicUsize::new(0));
    let app = {
        let (photo_reads, logins) = (photo_reads.clone(), logins.clone());
        Router::new().fallback(move |uri: axum::http::Uri| {
            let response = if uri.path().ends_with("/auth") {
                logins.fetch_add(1, Ordering::SeqCst);
                scripted(200, json!({"sessionToken": "token"}))
            } else if photo_reads.fetch_add(1, Ordering::SeqCst) == 0 {
                scripted(403, json!({}))
            } else {
                scripted(200, json!({"thumbnail": "AQID"}))
            };
            async move { response }
        })
    };
    let (url, task) = spawn_app(app).await;
    let (client, root) = make_client(ServerRegion::Tw, &url).await;
    assert!(!client.credentials.recovers_photo_reads());
    client.sessions.write().push(session(ServerRegion::Tw, "1"));
    let session_logins = logins.load(Ordering::SeqCst);
    assert!(client.get_nuverse_mysekai_image("1", "2").await.is_err());
    assert_eq!(logins.load(Ordering::SeqCst), session_logins, "no relogin");
    assert_eq!(photo_reads.load(Ordering::SeqCst), 1, "no retry");
    assert_eq!(
        client.get_nuverse_mysekai_image("1", "2").await.unwrap(),
        vec![1, 2, 3]
    );
    task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// The incident this exists for: the primary egress IP is rejected at login
// while the same accounts log in fine through another node. The region
// must move to the standby by itself, keep its accounts, and return to the
// primary once it accepts logins again.
#[tokio::test]
async fn blocked_egress_fails_over_to_a_standby_and_back() {
    let primary = spawn_route(403, 200).await;
    let standby = spawn_route(200, 200).await;
    let (client, root) =
        make_egress_client(&[("primary", &primary.url), ("standby", &standby.url)]).await;
    write_accounts(&root, &["10", "11"]);
    client.reload_accounts().await.unwrap();

    let status = client.egress.status();
    assert_eq!(status.active, "standby");
    assert!(!status.primary && !status.gated);
    assert_eq!(status.switches, 1);
    assert_eq!(client.session_count(), 2, "no account is lost");
    assert_eq!((primary.logins(), standby.logins()), (2, 2));
    for _ in 0..2 {
        client.get_game_api(PROFILE, None).await.unwrap();
    }
    assert_eq!(standby.logins(), 2, "sessions are already logged in");

    // Not due yet: the tick leaves the primary alone.
    client.egress_tick().await;
    assert_eq!(primary.logins(), 2);

    // Still blocked when due: stay on the standby.
    client.egress.expire_timers_for_test();
    client.egress_tick().await;
    assert_eq!(primary.logins(), 3);
    assert_eq!(client.egress.active_name(), "standby");

    primary.set_login_status(200);
    client.egress.expire_timers_for_test();
    client.egress_tick().await;
    assert_eq!(client.egress.active_name(), "primary");
    assert_eq!(primary.logins(), 4);
    // The other session logs in again through the primary before its
    // next call; the probe session is already there.
    for _ in 0..2 {
        client.get_game_api(PROFILE, None).await.unwrap();
    }
    assert_eq!((primary.logins(), standby.logins()), (5, 2));
    primary.task.abort();
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A stale app identity is rejected on every route. The region must stay
// put, stop logging in, and recover as soon as a new identity is applied.
#[tokio::test]
async fn identity_fault_closes_the_gate_instead_of_switching() {
    let primary = spawn_route(426, 200).await;
    let standby = spawn_route(426, 200).await;
    let (client, root) =
        make_egress_client(&[("primary", &primary.url), ("standby", &standby.url)]).await;
    write_accounts(&root, &["10", "11"]);
    // `init` as at startup: it records the version file as applied.
    client.init().await.unwrap();

    let status = client.egress.status();
    assert_eq!(status.active, "primary");
    assert!(status.gated);
    assert_eq!(status.switches, 0);
    assert_eq!(client.session_count(), 2);
    assert_eq!((primary.logins(), standby.logins()), (2, 1));

    let session = client.get_session().unwrap();
    assert!(matches!(
        client.login(&session).await,
        Err(AppError::UpgradeRequired)
    ));
    assert!(client.get_game_api(PROFILE, None).await.is_err());
    assert_eq!(
        (primary.logins(), standby.logins()),
        (2, 1),
        "no login leaves the node while the gate is closed"
    );

    // Re-reading an unchanged version file changes nothing.
    client.refresh_version().await.unwrap();
    assert!(client.egress.is_gated());

    // A new identity resets the gate, whether it is applied directly
    // (the app-identity push) or found in the file by a recovery.
    primary.set_login_status(200);
    std::fs::write(
        root.join("version.json"),
        r#"{"appVersion":"6.1.0","appHash":"hash","dataVersion":"data","assetVersion":"asset"}"#,
    )
    .unwrap();
    client.refresh_version().await.unwrap();
    assert!(!client.egress.is_gated(), "a new identity resets the gate");
    assert_eq!(client.wire_header("X-App-Version").unwrap(), "6.1.0");
    client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(client.egress.active_name(), "primary");
    primary.task.abort();
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A pushed identity reaches the gate through the region's version state,
// which `/internal/app-identity` and the registry's syncer write through
// without touching the client.
#[tokio::test]
async fn a_pushed_identity_reopens_the_login_gate() {
    use crate::client::VersionEvent;
    let primary = spawn_route(426, 200).await;
    let standby = spawn_route(426, 200).await;
    let (client, root) =
        make_egress_client(&[("primary", &primary.url), ("standby", &standby.url)]).await;
    write_accounts(&root, &["10", "11"]);
    client.init().await.unwrap();
    assert!(client.egress.is_gated());

    let same = crate::updater::master::AppIdentity {
        app_version: "6.0.2".to_string(),
        app_hash: "hash".to_string(),
    };
    let state = client.version_state().clone();
    state.apply(VersionEvent::Pushed(same)).await.unwrap();
    assert!(
        client.egress.is_gated(),
        "the same identity changes nothing"
    );

    primary.set_login_status(200);
    let older = crate::updater::master::AppIdentity {
        app_version: "6.0.1".to_string(),
        app_hash: "hash".to_string(),
    };
    let applied = state.apply(VersionEvent::Pushed(older)).await.unwrap();
    assert!(applied.identity_changed);
    assert!(
        !client.egress.is_gated(),
        "a pushed downgrade resets the gate"
    );
    client.get_game_api(PROFILE, None).await.unwrap();
    primary.task.abort();
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// What a game call sends follows every version event, through the one
// owner (`VersionState`): start-up, an app-identity push (a downgrade
// included), a relogin's versions, a re-read of a file another process
// wrote (the standby's external version writer), a published master
// version. Each identity header goes out exactly once, a configured one
// included.
#[tokio::test]
async fn game_calls_carry_the_identity_of_every_version_event() {
    use crate::client::{DataVersions, VersionEvent};
    type Seen = Arc<Mutex<Vec<[String; 4]>>>;
    let seen: Seen = Arc::default();
    let app = {
        let seen = seen.clone();
        Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
                let response = if uri.path() == "/api/user/auth" {
                    scripted(200, json!({"sessionToken": "token"}))
                } else {
                    let one = |name: &str| {
                        let values: Vec<_> = headers.get_all(name).iter().collect();
                        assert_eq!(values.len(), 1, "{name} sent once");
                        values[0].to_str().unwrap().to_string()
                    };
                    seen.lock().push([
                        one("x-app-version"),
                        one("x-app-hash"),
                        one("x-data-version"),
                        one("x-asset-version"),
                    ]);
                    scripted(200, json!({"result": "ok"}))
                };
                async move { response }
            },
        )
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = temp_dir("identity");
    let mut server_config = config(&url, &root);
    server_config
        .headers
        .insert("X-App-Version".to_string(), "configured".to_string());
    let client = SekaiClient::new(
        ServerRegion::Cn,
        server_config,
        None,
        None,
        SekaiClient::build_http_client(None).unwrap(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(client.wire_header("X-App-Version").unwrap(), "configured");
    assert!(!client.headers.lock().contains_key("X-App-Version"));
    assert_eq!(client.wire_header("X-Test").unwrap(), "yes");
    std::fs::write(
        root.join("accounts/account.json"),
        r#"{"userId":12,"deviceId":"d","accessToken":"a"}"#,
    )
    .unwrap();
    client.init().await.unwrap();
    let call = || async {
        client.get_game_api(PROFILE, None).await.unwrap();
        seen.lock().last().cloned().unwrap()
    };
    let expect = |values: [&str; 4]| values.map(str::to_string);
    assert_eq!(call().await, expect(["6.0.2", "hash", "data", "asset"]));

    let state = client.version_state();
    let pushed = crate::updater::master::AppIdentity {
        app_version: "6.0.1".to_string(),
        app_hash: "pushed".to_string(),
    };
    state.apply(VersionEvent::Pushed(pushed)).await.unwrap();
    assert_eq!(call().await, expect(["6.0.1", "pushed", "data", "asset"]));

    state
        .apply(VersionEvent::LoginSupplied(DataVersions {
            data_version: "d2".to_string(),
            asset_version: "a2".to_string(),
        }))
        .await
        .unwrap();
    assert_eq!(call().await, expect(["6.0.1", "pushed", "d2", "a2"]));
    client.refresh_version().await.unwrap();
    assert_eq!(call().await, expect(["6.0.1", "pushed", "d2", "a2"]));

    std::fs::write(
        root.join("version.json"),
        r#"{"appVersion":"6.2.0","appHash":"ext","dataVersion":"d3","assetVersion":"a3"}"#,
    )
    .unwrap();
    client.refresh_version().await.unwrap();
    assert_eq!(call().await, expect(["6.2.0", "ext", "d3", "a3"]));

    state
        .apply(VersionEvent::Published(VersionInfo {
            app_version: "1.0.0".to_string(),
            app_hash: "ignored".to_string(),
            data_version: "d4".to_string(),
            asset_version: "a4".to_string(),
            asset_hash: String::new(),
            cdn_version: 4,
        }))
        .await
        .unwrap();
    assert_eq!(call().await, expect(["6.2.0", "ext", "d4", "a4"]));
    assert_eq!(client.version().cdn_version, 4);
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// The 2026-11-12 CN outage: a data update made the game answer 426, the
// relogin succeeded but (Nuverse 6.4) carried no versions, so the headers
// stayed stale and every request relogged in, about five logins a second
// until the egress IP was refused. One relogin must now pick the new
// versions up from the metadata endpoint and the call must go through.
#[tokio::test]
async fn nuverse_data_update_recovers_with_one_relogin() {
    let logins = Arc::new(AtomicUsize::new(0));
    let app = {
        let logins = logins.clone();
        Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
                let path = uri.path().to_string();
                let response = if path == "/api/user/auth" {
                    logins.fetch_add(1, Ordering::SeqCst);
                    scripted(200, json!({"sessionToken": "token"}))
                } else if path.ends_with("/login") {
                    scripted(
                        200,
                        json!({"dataVersion": "new", "assetVersion": "new-asset", "cdnVersion": 1}),
                    )
                } else if headers.get("x-data-version").is_some_and(|v| v == "new") {
                    scripted(200, json!({"result": "ok"}))
                } else {
                    scripted(426, json!({}))
                };
                async move { response }
            },
        )
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (client, root) = make_client(ServerRegion::Cn, &url).await;
    std::fs::write(
        root.join("accounts/account.json"),
        r#"{"userId":12,"deviceId":"d","accessToken":"a"}"#,
    )
    .unwrap();
    client.init().await.unwrap();
    assert_eq!(logins.load(Ordering::SeqCst), 1);
    assert_eq!(client.wire_header("X-Data-Version").unwrap(), "data");

    let (value, status) = client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!((status, &value["result"]), (200, &json!("ok")));
    assert_eq!(logins.load(Ordering::SeqCst), 2, "one relogin, not a loop");
    assert_eq!(client.wire_header("X-Data-Version").unwrap(), "new");
    assert!(!client.egress.is_gated());
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// The same data update with calls in flight on several accounts. One
// request's recovery must not undo another's: re-reading the (still
// stale) version file used to put the old data version back, so every
// call in flight got a 426 and relogged in, at about the request rate.
#[tokio::test]
async fn concurrent_calls_through_a_data_update_relogin_once_per_account() {
    let logins = Arc::new(AtomicUsize::new(0));
    let app = {
        let logins = logins.clone();
        Router::new().fallback(
                move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
                    let logins = logins.clone();
                    async move {
                        let path = uri.path();
                        if path == "/api/user/auth" {
                            logins.fetch_add(1, Ordering::SeqCst);
                            scripted(200, json!({"sessionToken": "token"}))
                        } else if path.ends_with("/login") {
                            scripted(
                                200,
                                json!({"dataVersion": "new", "assetVersion": "new-asset", "cdnVersion": 1}),
                            )
                        } else {
                            // Keep calls overlapping.
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            if headers.get("x-data-version").is_some_and(|v| v == "new") {
                                scripted(200, json!({"result": "ok"}))
                            } else {
                                scripted(426, json!({}))
                            }
                        }
                    }
                },
            )
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (client, root) = make_client(ServerRegion::Cn, &url).await;
    for user in [12, 13, 14] {
        std::fs::write(
            root.join(format!("accounts/{user}.json")),
            format!(r#"{{"userId":{user},"deviceId":"d","accessToken":"a"}}"#),
        )
        .unwrap();
    }
    client.init().await.unwrap();
    assert_eq!(logins.load(Ordering::SeqCst), 3);

    let results =
        futures::future::join_all((0..12).map(|_| client.get_game_api(PROFILE, None))).await;
    for result in results {
        let (value, status) = result.expect("every call rides out the update");
        assert_eq!((status, &value["result"]), (200, &json!("ok")));
    }
    let relogins = logins.load(Ordering::SeqCst) - 3;
    assert!(
        (1..=3).contains(&relogins),
        "at most one relogin per account, got {relogins}"
    );
    assert!(!client.egress.is_gated());

    // The version file still holds the old data version. Re-reading it
    // (every later 426 recovery does) must not take the headers back.
    client.refresh_version().await.unwrap();
    assert_eq!(client.wire_header("X-Data-Version").unwrap(), "new");
    client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(logins.load(Ordering::SeqCst) - 3, relogins);

    // A version file that does move on is applied.
    std::fs::write(
        root.join("version.json"),
        r#"{"appVersion":"6.0.2","appHash":"hash","dataVersion":"newer","assetVersion":"asset"}"#,
    )
    .unwrap();
    client.refresh_version().await.unwrap();
    assert_eq!(client.wire_header("X-Data-Version").unwrap(), "newer");
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// Logins that succeed while the game keeps answering 426 must not loop:
// one relogin per request, then the gate, then no logins at all.
#[tokio::test]
async fn futile_relogins_are_cut_off() {
    // The same on the decoded and the raw path.
    for raw in [false, true] {
        let game = spawn_route(200, 426).await;
        let (client, root) = make_client(ServerRegion::En, &game.url).await;
        write_accounts(&root, &["10", "11"]);
        client.reload_accounts().await.unwrap();
        assert_eq!(game.logins(), 2);

        for expected_logins in [3, 4] {
            assert!(matches!(
                call_path(&client, raw).await,
                Err(AppError::UpgradeRequired)
            ));
            assert_eq!(game.logins(), expected_logins, "one relogin per request");
        }
        assert!(client.egress.is_gated(), "raw={raw}");
        assert!(matches!(
            call_path(&client, raw).await,
            Err(AppError::UpgradeRequired)
        ));
        assert_eq!(game.logins(), 4, "gated: no further logins");

        game.set_api_status(200);
        call_path(&client, raw).await.unwrap();
        assert!(!client.egress.is_gated(), "a working call reopens the gate");
        game.task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

// The login rate, its failures by reason, the standby probe and the
// switch it causes, and the calls that follow are all counted.
#[tokio::test]
async fn failover_logins_probes_and_calls_are_counted() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let primary = spawn_route(403, 200).await;
    let standby = spawn_route(200, 200).await;
    let (client, root) =
        make_egress_client(&[("primary", &primary.url), ("standby", &standby.url)]).await;
    write_accounts(&root, &["10", "11"]);
    client.reload_accounts().await.unwrap();
    let en = ("region", "en");
    assert_eq!(capture.counter(names::LOGIN_ATTEMPTS, &[en]), 4);
    // A CP login refused with 403 decodes as a session error.
    assert_eq!(
        capture.counter(names::LOGIN_FAILURES, &[en, ("reason", "session_error")]),
        2
    );
    assert_eq!(capture.counter(names::LOGIN_SUCCESS, &[en]), 2);
    assert_eq!(
        capture.counter(
            names::EGRESS_PROBES,
            &[
                en,
                ("route", "standby"),
                ("kind", "standby"),
                ("outcome", "success")
            ]
        ),
        1
    );
    assert_eq!(
        capture.counter(names::EGRESS_SWITCHES, &[en, ("route", "standby")]),
        1
    );
    assert_eq!(
        capture.gauge(names::EGRESS_ACTIVE_ROUTE, &[en, ("route", "standby")]),
        Some(1.0)
    );

    client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(
        capture.counter(
            names::GAME_API_REQUESTS,
            &[en, ("endpoint", "profile"), ("outcome", "ok")]
        ),
        1
    );
    assert_eq!(
        capture.histogram_count(names::GAME_API_DURATION, &[en, ("endpoint", "profile")]),
        1
    );
    let call = ("purpose", "call");
    assert_eq!(
        capture.histogram_count(names::API_LOCK_WAIT, &[en, call]),
        1
    );
    assert_eq!(
        capture.gauge(names::API_LOCK_WAITERS, &[en, call]),
        Some(0.0)
    );

    client.egress.expire_timers_for_test();
    client.egress_tick().await;
    assert_eq!(
        capture.counter(
            names::EGRESS_PROBES,
            &[
                en,
                ("route", "primary"),
                ("kind", "failback"),
                ("outcome", "failure")
            ]
        ),
        1
    );
    // Probe logins are told apart from serving ones.
    let probe = ("purpose", "egress_probe");
    assert_eq!(capture.counter(names::LOGIN_ATTEMPTS, &[en, probe]), 2);
    assert_eq!(capture.counter(names::LOGIN_SUCCESS, &[en, probe]), 1);
    assert_eq!(
        capture.counter(names::LOGIN_FAILURES, &[en, probe]),
        1,
        "the failback check"
    );
    let failback = ("purpose", "failback");
    assert_eq!(
        capture.histogram_count(names::LOGIN_LOCK_WAIT, &[en, failback]),
        1
    );
    assert_eq!(
        capture.histogram_count(names::API_LOCK_WAIT, &[en, failback]),
        1
    );
    primary.task.abort();
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// The producer's every-minute version check logs in with a serving
// account. Its failures must not count against the serving egress route:
// before, two failed checks across two accounts probed the standbys and
// closed the login gate for the region's real traffic.
#[tokio::test]
async fn version_check_logins_never_close_the_gate_or_probe_standbys() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let primary = spawn_route(200, 200).await;
    let standby = spawn_route(200, 200).await;
    let (client, root) =
        make_egress_client(&[("primary", &primary.url), ("standby", &standby.url)]).await;
    write_accounts(&root, &["10", "11"]);
    client.reload_accounts().await.unwrap();
    assert_eq!((primary.logins(), standby.logins()), (2, 0));

    primary.set_login_status(403);
    for _ in 0..4 {
        let session = client.get_session().unwrap();
        let api = session.lock_api().await;
        assert!(client.probe_login_locked(&api).await.is_err());
    }
    let status = client.egress.status();
    assert_eq!(status.active, "primary");
    assert!(!status.gated, "version checks never close the gate");
    assert_eq!(status.switches, 0);
    assert_eq!(standby.logins(), 0, "and never probe a standby");
    assert_eq!(primary.logins(), 6);
    let en = ("region", "en");
    assert_eq!(
        capture.counter(names::VERSION_PROBE_LOGINS, &[en, ("result", "failed")]),
        4
    );
    let version_check = ("purpose", "version_check");
    assert_eq!(
        capture.counter(names::LOGIN_ATTEMPTS, &[en, version_check]),
        4
    );
    assert_eq!(
        capture.counter(names::LOGIN_FAILURES, &[en, version_check]),
        4
    );
    assert_eq!(
        capture.counter(names::LOGIN_ATTEMPTS, &[en, ("purpose", "serving")]),
        2,
        "the two account loads"
    );

    // Serving logins still do: two failures across two accounts probe
    // the standby, which accepts the account, so the region moves.
    for _ in 0..2 {
        let session = client.get_session().unwrap();
        let _ = client.login(&session).await;
    }
    assert_eq!(client.egress.active_name(), "standby");
    assert_eq!(standby.logins(), 1);
    let session = client.get_session().unwrap();
    let api = session.lock_api().await;
    client.probe_login_locked(&api).await.unwrap();
    assert_eq!(
        standby.logins(),
        2,
        "a version check follows the active route"
    );
    assert_eq!(
        capture.counter(names::VERSION_PROBE_LOGINS, &[en, ("result", "ok")]),
        1
    );
    primary.task.abort();
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A version-check login the game answers with maintenance (503) is
// counted as `maintenance`, not `failed`, and judges nothing: no switch, no
// gate, no standby probe.
#[tokio::test]
async fn a_version_check_during_maintenance_is_counted_as_maintenance() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let primary = spawn_route(200, 200).await;
    let standby = spawn_route(200, 200).await;
    let (client, root) =
        make_egress_client(&[("primary", &primary.url), ("standby", &standby.url)]).await;
    write_accounts(&root, &["10", "11"]);
    client.reload_accounts().await.unwrap();

    primary.set_login_status(503);
    for _ in 0..4 {
        let session = client.get_session().unwrap();
        assert!(matches!(
            client.probe_login(&session).await,
            Err(AppError::UnderMaintenance)
        ));
    }
    let status = client.egress.status();
    assert_eq!(status.active, "primary");
    assert!(!status.gated && status.switches == 0);
    assert_eq!(standby.logins(), 0);
    let en = ("region", "en");
    assert_eq!(
        capture.counter(
            names::VERSION_PROBE_LOGINS,
            &[en, ("result", "maintenance")]
        ),
        4
    );
    assert_eq!(
        capture.counter(names::VERSION_PROBE_LOGINS, &[en, ("result", "failed")]),
        0
    );
    primary.task.abort();
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A closed gate still stops a version check (no login leaves the node).
// Once the backoff runs out the check is the half-open probe like any
// login: it re-arms the gate with a doubled backoff, so a route that
// keeps rejecting sees one version-check login per backoff, not one a
// minute, even with no serving traffic to take the probe. A success
// reopens a gate a login failure closed.
#[tokio::test]
async fn version_check_logins_are_rationed_by_a_closed_gate() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let game = spawn_route(403, 200).await;
    let (client, root) = make_client(ServerRegion::En, &game.url).await;
    write_accounts(&root, &["10", "11"]);
    client.reload_accounts().await.unwrap();
    assert!(
        client.egress.is_gated(),
        "uniform rejection closes the gate"
    );
    let logins = game.logins();
    let probe = || async {
        let session = client.get_session().unwrap();
        let api = session.lock_api().await;
        client.probe_login_locked(&api).await
    };

    for _ in 0..3 {
        assert!(probe().await.is_err());
    }
    assert_eq!(game.logins(), logins, "no login behind a closed gate");
    let en = ("region", "en");
    assert_eq!(
        capture.counter(names::VERSION_PROBE_LOGINS, &[en, ("result", "gated")]),
        3
    );

    // Backoff over: one check logs in (and fails) and re-arms the gate
    // with a doubled backoff; the checks after it are refused again.
    let mut backoffs = Vec::new();
    for round in 1..=2 {
        client.egress.expire_timers_for_test();
        for _ in 0..5 {
            assert!(probe().await.is_err());
        }
        assert_eq!(
            game.logins(),
            logins + round,
            "one login per expired backoff"
        );
        let status = client.egress.status();
        assert!(status.gated, "a failed check leaves the gate re-armed");
        backoffs.push(status.gate_secs_left.unwrap());
    }
    assert!(
        backoffs[0] > 30 && backoffs[1] > backoffs[0],
        "the backoff doubles: {backoffs:?}"
    );
    assert_eq!(
        capture.counter(names::VERSION_PROBE_LOGINS, &[en, ("result", "failed")]),
        2
    );
    assert!(
        client.egress.check_gate().is_err(),
        "serving logins stay behind the re-armed gate"
    );

    // A successful check reopens a login-caused gate.
    game.set_login_status(200);
    client.egress.expire_timers_for_test();
    probe().await.unwrap();
    assert!(!client.egress.is_gated());
    client.get_game_api(PROFILE, None).await.unwrap();
    game.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

/// A game for the version check: logins answer with the queued
/// statuses (then 200) and, when they succeed, carry `login_versions`;
/// the Nuverse login metadata endpoint reports `meta-data` /
/// `meta-asset`; a game call is answered only when it carries the data
/// version `serving_version`, and refused with 426 otherwise.
struct VersionCheckGame {
    url: String,
    statuses: Arc<Mutex<std::collections::VecDeque<u16>>>,
    logins: Arc<AtomicUsize>,
    metadata_reads: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl VersionCheckGame {
    fn logins(&self) -> usize {
        self.logins.load(Ordering::SeqCst)
    }

    fn metadata_reads(&self) -> usize {
        self.metadata_reads.load(Ordering::SeqCst)
    }
}

async fn spawn_version_check_game(
    login_versions: serde_json::Value,
    serving_version: &'static str,
) -> VersionCheckGame {
    let statuses = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let logins = Arc::new(AtomicUsize::new(0));
    let metadata_reads = Arc::new(AtomicUsize::new(0));
    let app = {
        let (statuses, logins, metadata_reads) =
            (statuses.clone(), logins.clone(), metadata_reads.clone());
        Router::new().fallback(
                move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
                    let path = uri.path().to_string();
                    let response = if path.ends_with("/auth") {
                        logins.fetch_add(1, Ordering::SeqCst);
                        let status = statuses.lock().pop_front().unwrap_or(200);
                        let mut body = login_versions.clone();
                        body["sessionToken"] = json!("token");
                        scripted(status, body)
                    } else if path.ends_with("/login") {
                        metadata_reads.fetch_add(1, Ordering::SeqCst);
                        scripted(
                            200,
                            json!({"dataVersion": "meta-data", "assetVersion": "meta-asset", "cdnVersion": 7}),
                        )
                    } else if headers
                        .get("x-data-version")
                        .is_some_and(|value| value == serving_version)
                    {
                        scripted(200, json!({"result": "ok"}))
                    } else {
                        scripted(426, json!({}))
                    };
                    async move { response }
                },
            )
    };
    let (url, task) = spawn_app(app).await;
    VersionCheckGame {
        url,
        statuses,
        logins,
        metadata_reads,
        task,
    }
}

// `probe_login` (the producer's check, `/internal/login-probe`) recovers
// a login refused with 426 inside the client: it re-reads the version
// file, logs in once more and adopts that login's data/asset versions,
// as a game call's 426 recovery does, so the serving calls that follow
// do not each run into the same 426 (they used to: the check left the
// headers alone). None of it judges the serving route: no futility, no
// standby probe, no gate; a relogin refused with 426 again fails the
// check at once instead of waiting for an app update.
#[tokio::test]
async fn the_version_check_recovers_a_426_without_judging_the_route() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let primary = spawn_version_check_game(
        json!({"dataVersion": "d-new", "assetVersion": "a-new"}),
        "d-new",
    )
    .await;
    let standby = spawn_route(200, 200).await;
    let (mut client, root) =
        make_egress_client(&[("primary", &primary.url), ("standby", &standby.url)]).await;
    client.upgrade_retry_wait = Duration::from_secs(60);
    write_accounts(&root, &["10", "11"]);
    client.init().await.unwrap();
    assert_eq!(primary.logins(), 2);
    assert_eq!(client.wire_header("X-Data-Version").unwrap(), "data");

    primary.statuses.lock().push_back(426);
    let session = client.get_session().unwrap();
    let metadata = client.probe_login(&session).await.unwrap();
    assert_eq!(
        (
            metadata.data_version.as_str(),
            metadata.asset_version.as_str()
        ),
        ("d-new", "a-new")
    );
    assert_eq!(primary.logins(), 4, "the refused login and one more");
    assert_eq!(client.wire_header("X-Data-Version").unwrap(), "d-new");
    assert_eq!(client.wire_header("X-Asset-Version").unwrap(), "a-new");
    assert_eq!(primary.metadata_reads(), 0, "a CP login carries them");
    for _ in 0..2 {
        client.get_game_api(PROFILE, None).await.unwrap();
    }
    assert_eq!(primary.logins(), 4, "serving calls need no relogin");

    let started = std::time::Instant::now();
    for _ in 0..4 {
        primary.statuses.lock().extend([426, 426]);
        let session = client.get_session().unwrap();
        assert!(matches!(
            client.probe_login(&session).await,
            Err(AppError::UpgradeRequired)
        ));
    }
    assert!(started.elapsed() < Duration::from_secs(10), "no wait");
    assert_eq!(primary.logins(), 12, "two logins per check, no more");
    let status = client.egress.status();
    assert_eq!(status.active, "primary");
    assert!(!status.gated, "version checks never close the gate");
    assert_eq!(status.switches, 0);
    assert_eq!(standby.logins(), 0, "and never probe a standby");
    let en = ("region", "en");
    assert_eq!(
        capture.counter(names::VERSION_PROBE_LOGINS, &[en, ("result", "failed")]),
        9
    );
    assert_eq!(
        capture.counter(names::VERSION_PROBE_LOGINS, &[en, ("result", "ok")]),
        1
    );
    assert_eq!(capture.counter(names::FUTILE_RECOVERIES, &[en]), 0);
    assert_eq!(capture.counter(names::RELOGINS, &[en]), 0);
    client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(primary.logins(), 12);
    primary.task.abort();
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A Nuverse relogin (6.4+) carries no versions: the check reads them
// from the login metadata endpoint, once, and that moves the headers.
#[tokio::test]
async fn the_version_check_reads_nuverse_versions_once_after_a_426() {
    let game = spawn_version_check_game(json!({}), "meta-data").await;
    let (client, root) = make_client(ServerRegion::Tw, &game.url).await;
    client.refresh_version().await.unwrap();
    let account = session(ServerRegion::Tw, "12");
    client.sessions.write().push(account.clone());

    game.statuses.lock().push_back(426);
    let metadata = client.probe_login(&account).await.unwrap();
    assert_eq!(metadata.data_version, "meta-data");
    assert_eq!(metadata.cdn_version, 7);
    assert_eq!((game.logins(), game.metadata_reads()), (2, 1));
    assert_eq!(client.wire_header("X-Data-Version").unwrap(), "meta-data");
    assert_eq!(client.wire_header("X-Asset-Version").unwrap(), "meta-asset");
    client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(game.logins(), 2, "the call needs no relogin");

    // Without a 426 the check is one login and one metadata read.
    client.probe_login(&account).await.unwrap();
    assert_eq!((game.logins(), game.metadata_reads()), (3, 2));
    assert!(!client.egress.is_gated());
    game.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// Relogins by trigger, futile recoveries, the futility gate and the
// logins it refuses.
#[tokio::test]
async fn relogins_futility_and_gate_rejections_are_counted() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let game = spawn_route(200, 426).await;
    let (client, root) = make_client(ServerRegion::En, &game.url).await;
    write_accounts(&root, &["10", "11"]);
    client.reload_accounts().await.unwrap();
    for _ in 0..3 {
        assert!(client.get_game_api(PROFILE, None).await.is_err());
    }
    let en = ("region", "en");
    // Every request went for a relogin; the gate refused the third one.
    assert_eq!(
        capture.counter(names::RELOGINS, &[en, ("trigger", "426")]),
        3
    );
    assert_eq!(
        capture.counter(
            names::FUTILE_RECOVERIES,
            &[en, ("kind", "upgrade_required")]
        ),
        2
    );
    assert_eq!(
        capture.counter(names::EGRESS_GATE_CLOSURES, &[en, ("cause", "futile")]),
        1
    );
    assert_eq!(capture.gauge(names::EGRESS_GATE_CLOSED, &[en]), Some(1.0));
    assert!(capture.counter(names::LOGIN_GATE_REJECTIONS, &[en]) >= 1);
    assert_eq!(
        capture.counter(
            names::GAME_API_REQUESTS,
            &[en, ("endpoint", "profile"), ("outcome", "upgrade_required")]
        ),
        3
    );
    game.set_api_status(200);
    client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(capture.gauge(names::EGRESS_GATE_CLOSED, &[en]), Some(0.0));
    game.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// Calls that never get an HTTP response (the route itself is down) move
// the region to a standby that reaches the game.
#[tokio::test]
async fn unreachable_egress_fails_over_on_game_calls() {
    let dead_url = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let standby = spawn_route(200, 200).await;
    let (client, root) =
        make_egress_client(&[("primary", &dead_url), ("standby", &standby.url)]).await;
    let sessions = vec![
        session(ServerRegion::En, "10"),
        session(ServerRegion::En, "11"),
    ];
    for session in &sessions {
        session.set_session_token(Some("token".to_string()));
    }
    *client.sessions.write() = sessions;

    for _ in 0..2 {
        assert!(matches!(
            client.get_game_api(PROFILE, None).await,
            Err(AppError::NetworkError(_))
        ));
    }
    assert_eq!(client.egress.active_name(), "standby");
    assert!(!client.egress.is_gated());
    for _ in 0..2 {
        client.get_game_api(PROFILE, None).await.unwrap();
    }
    assert_eq!(
        standby.logins(),
        2,
        "each session logged in on the new route"
    );
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A standby must hold the master's accounts without using them: a login
// there would displace the master's sessions. It loads only the pushed
// set, and an account logs in the first time a request needs it.
#[tokio::test]
async fn standby_stores_pushed_accounts_and_logs_in_only_on_use() {
    let game = spawn_route(200, 200).await;
    let root = temp_dir("standby");
    let mut config = config(&game.url, &root);
    config.account_sync.receive = true;
    // A hand-copied file next to the pushed set would double an account.
    write_accounts(&root, &["99"]);
    let client = SekaiClient::new(
        ServerRegion::En,
        config,
        None,
        None,
        SekaiClient::build_http_client(None).unwrap(),
        None,
    )
    .await
    .unwrap();
    client.init().await.unwrap();
    assert_eq!(client.session_count(), 0, "nothing pushed yet");

    let pushed = vec![
        json!({"userId": "10", "deviceId": "d", "credential": "c"}),
        json!({"userId": "11", "deviceId": "d", "credential": "c"}),
    ];
    assert!(client.import_accounts(&pushed, false).await.unwrap());
    assert_eq!(
        client.session_count(),
        2,
        "loaded before the push is acknowledged"
    );
    assert!(
        !client.import_accounts(&pushed, false).await.unwrap(),
        "an identical set is not rewritten"
    );
    let stored = root.join("accounts").join(SYNCED_ACCOUNTS_FILE);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&stored).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "credentials are owner-only");
    }
    let leftovers = std::fs::read_dir(root.join("accounts"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftovers, 0);

    client.reload_accounts().await.unwrap();
    assert_eq!(client.session_count(), 2);
    assert_eq!(game.logins(), 0, "loading does not log in");
    client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(game.logins(), 1, "only the account that served logged in");

    // The account watcher reloads the set the push already loaded: the
    // session that logged in keeps its login (it used to be replaced by
    // a logged-out one, so the next call logged in again).
    let epoch = client.egress.epoch();
    let served = sessions_by_user(&client)
        .into_values()
        .find(|session| !session.needs_login_on(epoch))
        .expect("the account that served");
    client.reload_accounts().await.unwrap();
    let after = sessions_by_user(&client);
    assert_eq!(after.len(), 2);
    assert!(Arc::ptr_eq(&after[&served.user_id()], &served));
    assert!(!served.needs_login_on(epoch));
    assert!(served.get_session_token().is_some());
    // Nor does that reload reopen the gate: what closed it (here two
    // futile recoveries) still holds, and reopening it would let logins
    // out again from a route just found blocked.
    for session in after.values() {
        client
            .egress
            .note_futile(epoch, session.key(), &AppError::SessionError, 2);
    }
    assert!(client.egress.is_gated());
    client.reload_accounts().await.unwrap();
    assert!(
        client.egress.is_gated(),
        "an unchanged set keeps the verdict"
    );
    // A push that changes one account keeps the other's session.
    let mut changed = pushed.clone();
    changed[1] = json!({"userId": "11", "deviceId": "d", "credential": "rotated"});
    assert!(client.import_accounts(&changed, false).await.unwrap());
    assert!(!client.egress.is_gated(), "a changed set resets the gate");
    let rotated = sessions_by_user(&client);
    assert_eq!(rotated.len(), 2);
    assert!(Arc::ptr_eq(&rotated["10"], &after["10"]));
    assert!(!Arc::ptr_eq(&rotated["11"], &after["11"]));
    assert!(
        rotated["11"].needs_login(),
        "a changed account starts logged out"
    );
    assert_eq!(game.logins(), 1, "loading does not log in");
    assert!(client.import_accounts(&pushed, false).await.unwrap());

    for bad in [
        vec![],
        vec![json!("not an object")],
        vec![json!({"userId": "12", "deviceId": "d"})],
    ] {
        assert!(matches!(
            client.import_accounts(&bad, false).await,
            Err(AppError::ParseError(_))
        ));
    }
    assert_eq!(
        std::fs::read(&stored).unwrap(),
        serde_json::to_vec(&pushed).unwrap(),
        "a rejected push leaves the stored set alone"
    );

    // Only an explicit clear removes the set, and the pool with it.
    assert!(client.import_accounts(&[], true).await.unwrap());
    assert!(!stored.exists());
    assert_eq!(client.session_count(), 0);
    assert!(
        !client.import_accounts(&[], true).await.unwrap(),
        "clearing an empty standby is a no-op"
    );
    game.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn master_exports_account_files_and_refuses_pushes() {
    let (client, root) = make_client(ServerRegion::En, "http://127.0.0.1:1").await;
    let (none, files) = client.export_accounts().unwrap();
    assert!(none.is_empty());
    assert_eq!(
        files,
        Some(0),
        "an existing empty directory is a confirmed empty set"
    );
    write_accounts(&root, &["10"]);
    std::fs::write(
            root.join("accounts/batch.json"),
            r#"[{"userId":"11","deviceId":"d","credential":"c"},{"userId":"12","deviceId":"d","credential":"c"}, 7, {"userId":"13","deviceId":"d"}]"#,
        )
        .unwrap();
    std::fs::write(root.join("accounts/broken.json"), "{").unwrap();
    std::fs::write(root.join("accounts/notes.txt"), "ignored").unwrap();
    let (exported, files) = client.export_accounts().unwrap();
    assert_eq!(files, Some(3), "broken.json counts as a file");
    let ids: Vec<&str> = exported
        .iter()
        .map(|account| account["userId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["10", "11", "12"]);
    assert_eq!(
        exported,
        client.export_accounts().unwrap().0,
        "stable order"
    );

    assert!(matches!(
        client.import_accounts(&exported, false).await,
        Err(AppError::Forbidden(_))
    ));
    std::fs::remove_dir_all(root).unwrap();
}

// The account set pushed to standbys must be byte-identical between runs
// whatever order the directory lists files in, because the standby skips
// a push whose bytes it already holds: files sorted by path, objects with
// their own key order.
#[tokio::test]
async fn exported_account_push_is_byte_stable() {
    let (client, root) = make_client(ServerRegion::En, "http://127.0.0.1:1").await;
    for (file, body) in [
        (
            "b.json",
            r#"{"credential":"c","userId":"20","deviceId":"d"}"#,
        ),
        (
            "a.json",
            r#"[{"userId":"10","credential":"c","deviceId":"d"},{"deviceId":"d","userId":"11","credential":"c"}]"#,
        ),
        (
            "c.json",
            r#"{"userId":"30","deviceId":"d","credential":"c"}"#,
        ),
    ] {
        std::fs::write(root.join("accounts").join(file), body).unwrap();
    }
    let push = |accounts| {
        serde_json::to_string(&crate::upstream::AccountPushRequest {
            server: "en".to_string(),
            accounts,
            clear: false,
        })
        .unwrap()
    };
    let (first, _) = client.export_accounts().unwrap();
    let expected = concat!(
        r#"{"server":"en","accounts":["#,
        r#"{"userId":"10","credential":"c","deviceId":"d"},"#,
        r#"{"deviceId":"d","userId":"11","credential":"c"},"#,
        r#"{"credential":"c","userId":"20","deviceId":"d"},"#,
        r#"{"userId":"30","deviceId":"d","credential":"c"}"#,
        r#"],"clear":false}"#
    );
    assert_eq!(push(first), expected);
    // Rewriting the files in another order changes nothing on the wire.
    for file in ["c.json", "a.json", "b.json"] {
        let path = root.join("accounts").join(file);
        let body = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, body).unwrap();
    }
    assert_eq!(push(client.export_accounts().unwrap().0), expected);
    std::fs::remove_dir_all(root).unwrap();
}

/// A server that accepts connections, reads the request and closes the
/// socket without answering (a call that never got an HTTP response),
/// counting the requests by method.
async fn dropping_server() -> (String, Arc<Mutex<Vec<String>>>) {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let methods: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = methods.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut head = Vec::new();
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&head);
                if let Some(method) = line.split(' ').next().filter(|m| !m.is_empty()) {
                    seen.lock().push(method.to_string());
                }
                drop(socket);
            });
        }
    });
    (format!("http://{address}"), methods)
}

// Only GET is retried at the network layer. A POST that timed out or
// lost its connection may already have run on the game server (an entry,
// a purchase), so it is sent exactly once.
#[tokio::test]
async fn only_get_is_retried_at_the_network_layer() {
    let (url, methods) = dropping_server().await;
    let (client, root) = make_client(ServerRegion::En, &url).await;
    client.sessions.write().push(session(ServerRegion::En, "1"));
    let error = client.get_game_api("/game", None).await.unwrap_err();
    assert_eq!(error.kind(), "network");
    assert_eq!(methods.lock().clone(), ["GET", "GET"]);
    methods.lock().clear();
    let error = client
        .post_game_api_body("/game", &json!({"entry": true}), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "network");
    assert_eq!(methods.lock().clone(), ["POST"], "a POST is never resent");
    std::fs::remove_dir_all(root).unwrap();
}

// Game request bodies must be msgpack MAPs. rmp_serde encodes a Rust
// struct as an ARRAY, which the game rejects or misreads; bodies reach
// the cryptor as JSON values (the router converts with
// `serde_json::to_value`), and login bodies use `to_vec_named`.
#[tokio::test]
async fn request_bodies_are_msgpack_maps() {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Entry {
        is_back_number: bool,
        submitted_at: i64,
    }
    let entry = Entry {
        is_back_number: false,
        submitted_at: 7,
    };
    let is_map = |bytes: &[u8]| matches!(bytes[0], 0x80..=0x8f | 0xde | 0xdf);
    let cryptor = SekaiCryptor::from_hex(KEY, IV).unwrap();
    // The trap itself: a struct packed directly is an array.
    let direct = cryptor
        .decrypt_msgpack(&cryptor.pack(&entry).unwrap())
        .unwrap();
    assert!(matches!(direct[0], 0x90..=0x9f), "struct -> msgpack array");

    // (path, encrypted body) of each request the game received.
    type Received = Arc<Mutex<Vec<(String, Vec<u8>)>>>;
    let bodies: Received = Arc::default();
    let seen = bodies.clone();
    let reply = encrypted(json!({"ok": true}));
    let app = Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
        let seen = seen.clone();
        let reply = reply.clone();
        async move {
            seen.lock().push((uri.path().to_string(), body.to_vec()));
            AxumResponse::builder()
                .header("content-type", "application/octet-stream")
                .body(Body::from(reply))
                .unwrap()
        }
    });
    let (url, server) = spawn_app(app).await;
    let (client, root) = make_client(ServerRegion::En, &url).await;
    client.sessions.write().push(session(ServerRegion::En, "1"));
    let client = Arc::new(client);
    let router = crate::upstream::RegionRouter::new(
        ServerRegion::En,
        Some((client.clone(), 0)),
        &[],
        reqwest::Client::new(),
    )
    .unwrap();
    router
        .post_game_api_body("/user/{userId}/entry", &entry, None)
        .await
        .unwrap();
    let (path, body) = bodies.lock().last().cloned().unwrap();
    assert_eq!(path, "/api/user/1/entry");
    let packed = cryptor.decrypt_msgpack(&body).unwrap();
    assert!(is_map(&packed), "router POST body is a map");
    assert_eq!(
        sekai_crypto::decode_msgpack_value(&packed).unwrap(),
        json!({"isBackNumber": false, "submittedAt": 7})
    );
    // Login bodies of both families.
    let cp = AccountType::CP(SekaiAccountCP {
        user_id: "1".to_string(),
        device_id: "d".to_string(),
        credential: "c".to_string(),
    });
    let nuverse = AccountType::Nuverse(SekaiAccountNuverse {
        user_id: "2".to_string(),
        device_id: "d".to_string(),
        access_token: "t".to_string(),
    });
    for account in [cp, nuverse] {
        assert!(is_map(&account.dump().unwrap()), "login body is a map");
    }
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A login still in flight when the region switches finishes on the route
// just left. Its token must not be used from the new IP: the session logs
// in again through the new route before its next call.
#[tokio::test]
async fn a_login_that_outlives_a_route_switch_is_repeated_on_the_new_route() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let primary = spawn_route(200, 200).await;
    let standby = spawn_route(200, 200).await;
    let (client, root) =
        make_egress_client(&[("primary", &primary.url), ("standby", &standby.url)]).await;
    let account = session(ServerRegion::En, "10");
    *client.sessions.write() = vec![account.clone()];

    // What `login` does, with the switch landing between the request and
    // the bookkeeping: the session is stamped with the route it used.
    let (epoch, route) = client.egress.active_route();
    client
        .login_via(
            &account.lock_api().await,
            route,
            None,
            crate::telemetry::LoginPurpose::Serving,
        )
        .await
        .unwrap();
    client.switch_egress("standby", None).unwrap();
    account.set_session_token(Some("minted-on-primary".to_string()));
    account.mark_logged_in(epoch);
    assert!(account.needs_login_on(client.egress.epoch()));

    client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(
        (primary.logins(), standby.logins()),
        (1, 1),
        "logged in again through the standby before the call"
    );
    assert!(!account.needs_login_on(client.egress.epoch()));
    let en = ("region", "en");
    assert_eq!(
        capture.counter(names::RELOGINS, &[en, ("trigger", "egress_switch")]),
        1,
        "counted as a relogin after the switch, not a first use"
    );
    assert_eq!(
        capture.counter(names::RELOGINS, &[en, ("trigger", "first_use")]),
        0
    );
    primary.task.abort();
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn operator_switch_holds_route_and_relogs_sessions() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let primary = spawn_route(200, 200).await;
    let standby = spawn_route(200, 200).await;
    let (client, root) =
        make_egress_client(&[("primary", &primary.url), ("standby", &standby.url)]).await;
    write_accounts(&root, &["10"]);
    client.reload_accounts().await.unwrap();
    assert_eq!(client.egress.active_name(), "primary");

    assert!(matches!(
        client.switch_egress("missing", None),
        Err(AppError::NotFound(_))
    ));
    client.switch_egress("standby", Some(true)).unwrap();
    assert!(client.get_session().unwrap().needs_login());
    client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!((primary.logins(), standby.logins()), (1, 1));
    let en = ("region", "en");
    assert_eq!(
        capture.counter(names::RELOGINS, &[en, ("trigger", "egress_switch")]),
        1
    );
    assert_eq!(
        capture.counter(names::RELOGINS, &[en, ("trigger", "first_use")]),
        0
    );
    // The relogin before the call waited on the login lock, then the api
    // lock, as a first use; the call itself on the api lock.
    let first_use = ("purpose", "first_use");
    assert_eq!(
        capture.histogram_count(names::LOGIN_LOCK_WAIT, &[en, first_use]),
        1
    );
    assert_eq!(
        capture.histogram_count(names::API_LOCK_WAIT, &[en, first_use]),
        1
    );
    assert_eq!(
        capture.histogram_count(names::API_LOCK_WAIT, &[en, ("purpose", "call")]),
        1
    );

    client.egress.expire_timers_for_test();
    client.egress_tick().await;
    let status = client.egress.status();
    assert_eq!(status.active, "standby", "held routes do not fail back");
    assert!(status.hold);
    primary.task.abort();
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn egress_config_builds_named_routes_and_rejects_duplicates() {
    let root = temp_dir("egress_config");
    let mut config = config("http://game.test", &root);
    config.egress = serde_yaml::from_str(
        "[{name: here, url: ''}, {url: 'http://127.0.0.1:9'}, {name: inherited}]",
    )
    .unwrap();
    let http = SekaiClient::build_http_client(None).unwrap();
    let client = SekaiClient::new(
        ServerRegion::Cn,
        config.clone(),
        None,
        None,
        http.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        client.egress.status().routes,
        ["here", "egress1", "inherited"]
    );

    config.egress[2].name = "here".to_string();
    let duplicate = SekaiClient::new(ServerRegion::Cn, config, None, None, http, None).await;
    assert!(matches!(duplicate, Err(AppError::ParseError(_))));
    std::fs::remove_dir_all(root).unwrap();
}

// A cookie-service outage at startup must not abort init: the client would
// be dropped for the process lifetime. Cookies heal lazily instead.
#[tokio::test]
async fn init_survives_cookie_service_outage() {
    let root = temp_dir("cookie_outage");
    let mut server_config = config("http://127.0.0.1:1", &root);
    server_config.require_cookies = true;
    let client = SekaiClient::new(
        ServerRegion::Jp,
        server_config,
        None,
        Some("http://127.0.0.1:1".to_string()),
        SekaiClient::build_http_client(None).unwrap(),
        None,
    )
    .await
    .unwrap();
    assert!(client.cookie_helper.is_some());
    client.init().await.unwrap();
    assert!(!client.headers.lock().contains_key("Cookie"));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn routes_sessions_and_builds_authenticated_requests() {
    let body = encrypted(json!({"ok": true}));
    let (url, server) = spawn_server(StaticResponse {
        status: 200,
        content_type: "application/octet-stream",
        body,
        session_token: Some("rotated"),
    })
    .await;
    let (client, root) = make_client(ServerRegion::En, &url).await;
    assert!(client.get_session().is_none());
    let first = session(ServerRegion::En, "1");
    let second = session(ServerRegion::En, "2");
    first.set_session_token(Some("old".to_string()));
    client.sessions.write().extend([first.clone(), second]);

    let mut params = HashMap::new();
    params.insert("q".to_string(), "value".to_string());
    let response = client
        .get_with_timeout(
            &first,
            "/user/{userId}/profile",
            Some(&params),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    let value: serde_json::Value = client.handle_response(response).await.unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(first.get_session_token().as_deref(), Some("rotated"));

    let response = client
        .post(&first, "/post", Some(&json!({"x": 1})), None)
        .await
        .unwrap();
    let (ordered, status) = client.handle_response_ordered(response).await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(ordered["ok"], true);

    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn classifies_binary_and_text_responses() {
    let cases = [
        (403, "application/octet-stream", "session"),
        (426, "application/octet-stream", "upgrade"),
        (503, "application/octet-stream", "maintenance"),
        (500, "application/octet-stream", "unknown"),
        (403, "application/xml", "cookie"),
        (503, "text/plain", "maintenance"),
        (500, "text/plain", "unknown"),
        (418, "text/plain", "invalid"),
    ];

    for (status, content_type, expected) in cases {
        let (url, server) = spawn_server(StaticResponse {
            status,
            content_type,
            body: b"failure".to_vec(),
            session_token: None,
        })
        .await;
        let (client, root) = make_client(ServerRegion::En, &url).await;
        let response = client
            .context()
            .http_client()
            .get(&url)
            .send()
            .await
            .unwrap();
        let error = client
            .handle_response::<serde_json::Value>(response)
            .await
            .unwrap_err();
        match expected {
            "session" => assert!(matches!(error, AppError::SessionError)),
            "upgrade" => assert!(matches!(error, AppError::UpgradeRequired)),
            "maintenance" => assert!(matches!(error, AppError::UnderMaintenance)),
            "cookie" => assert!(matches!(error, AppError::CookieExpired)),
            "invalid" => assert!(matches!(error, AppError::InvalidHttpStatus(418))),
            _ => assert!(matches!(error, AppError::Unknown { .. })),
        }
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    for status in [200, 400, 404, 409] {
        let (url, server) = spawn_server(StaticResponse {
            status,
            content_type: "application/octet-stream",
            body: encrypted(json!({"status": status})),
            session_token: None,
        })
        .await;
        let (client, root) = make_client(ServerRegion::En, &url).await;
        let response = client
            .context()
            .http_client()
            .get(&url)
            .send()
            .await
            .unwrap();
        let (value, actual) = client.handle_response_value(response).await.unwrap();
        assert_eq!(actual, status);
        assert_eq!(value["status"], status);
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn resolves_split_nuverse_metadata_without_changing_legacy_logins() {
    async fn metadata_handler(
        headers: axum::http::HeaderMap,
        body: axum::body::Bytes,
    ) -> AxumResponse<Body> {
        assert_eq!(headers["x-session-token"], "auth-token");
        assert!(!headers.contains_key("x-data-version"));
        assert!(!headers.contains_key("x-asset-version"));
        let payload: serde_json::Value = SekaiCryptor::from_hex(KEY, IV)
            .unwrap()
            .unpack(&body)
            .unwrap();
        assert_eq!(payload, json!({}));
        AxumResponse::builder()
            .header("content-type", "application/octet-stream")
            .header("x-session-token", "metadata-token")
            .body(Body::from(encrypted(json!({
                "dataVersion": "6.4.0.2", "assetVersion": "6.4.0", "cdnVersion": 274
            }))))
            .unwrap()
    }
    let app = Router::new().route(
        "/api/user/{id}/login",
        axum::routing::post(metadata_handler),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for region in [ServerRegion::Cn, ServerRegion::Tw, ServerRegion::Kr] {
        let (client, root) = make_client(region, &url).await;
        let account = session(region, "123");
        account.set_session_token(Some("auth-token".into()));
        let login = serde_json::from_value(json!({"sessionToken": "auth-token"})).unwrap();
        let result = client
            .resolve_login_version_metadata(&account.lock_api().await, login)
            .await
            .unwrap();
        assert_eq!(result.cdn_version, 274);
        assert_eq!(result.data_version, "6.4.0.2");
        assert_eq!(
            account.get_session_token().as_deref(),
            Some("metadata-token")
        );
        assert_eq!(client.wire_header("X-Data-Version").unwrap(), "6.4.0.2");
        std::fs::remove_dir_all(root).unwrap();
    }
    server.abort();
    for region in [ServerRegion::Tw, ServerRegion::Kr, ServerRegion::Jp] {
        let (client, root) = make_client(region, "http://127.0.0.1:1").await;
        let account = session(region, "123");
        let login = serde_json::from_value(json!({
            "dataVersion": "old-data", "assetVersion": "old-asset",
            "cdnVersion": if region.family() == ProtocolFamily::Cp { 0 } else { 200 }
        }))
        .unwrap();
        let result = client
            .resolve_login_version_metadata(&account.lock_api().await, login)
            .await
            .unwrap();
        assert_eq!(result.data_version, "old-data");
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn server_reported_app_versions_are_never_adopted() {
    // A login (and the Nuverse metadata probe) answering with an
    // appVersion/appHash must leave the version file, the in-memory state
    // and the X-App-Version / X-App-Hash headers alone.
    let reply = json!({
        "sessionToken": "login-token",
        "appVersion": "9.9.9",
        "appHash": "server-hash",
        "dataVersion": "d9",
        "assetVersion": "a9",
        "cdnVersion": 300,
    });
    let (url, server) = spawn_server(StaticResponse {
        status: 200,
        content_type: "application/octet-stream",
        body: encrypted(reply.clone()),
        session_token: None,
    })
    .await;
    for region in [ServerRegion::Jp, ServerRegion::Tw, ServerRegion::Cn] {
        let (client, root) = make_client(region, &url).await;
        client.refresh_version().await.unwrap();
        let file_before = std::fs::read(&client.config().version_path).unwrap();
        let account = session(region, "12");
        let login = client.login(&account).await.unwrap();
        assert_eq!(login.data_version, "d9");
        if region.family() == ProtocolFamily::Nuverse {
            client
                .fetch_nuverse_version_metadata(&account.lock_api().await)
                .await
                .unwrap();
        }
        let parsed: LoginResponse = serde_json::from_value(reply.clone()).unwrap();
        client.update_version_headers_from_login(&parsed);
        let headers = client.identity_headers();
        assert_eq!(headers.get("X-App-Version").unwrap(), "6.0.2", "{region:?}");
        assert_eq!(headers.get("X-App-Hash").unwrap(), "hash", "{region:?}");
        assert_eq!(headers.get("X-Data-Version").unwrap(), "d9", "{region:?}");
        assert_eq!(client.version().app_version, "6.0.2");
        assert_eq!(
            std::fs::read(&client.config().version_path).unwrap(),
            file_before
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    server.abort();
}

#[tokio::test]
async fn logs_in_and_drives_cp_and_nuverse_calls() {
    let login = json!({
        "sessionToken": "login-token",
        "dataVersion": "d2",
        "assetVersion": "a2",
        "userRegistration": {"userId": 777}
    });
    let (login_url, login_server) = spawn_server(StaticResponse {
        status: 200,
        content_type: "application/octet-stream",
        body: encrypted(login),
        session_token: Some("header-token"),
    })
    .await;
    let (cp, cp_root) = make_client(ServerRegion::En, &login_url).await;
    let cp_session = session(ServerRegion::En, "12");
    let response = cp.login(&cp_session).await.unwrap();
    assert_eq!(response.data_version, "d2");
    assert_eq!(cp_session.user_id(), "12");
    assert_eq!(
        cp_session.get_session_token().as_deref(),
        Some("login-token")
    );

    let (nuverse, nuverse_root) = make_client(ServerRegion::Tw, &login_url).await;
    let nuverse_session = session(ServerRegion::Tw, "0");
    nuverse.login(&nuverse_session).await.unwrap();
    assert_eq!(nuverse_session.user_id(), "777");

    let (cn, cn_root) = make_client(ServerRegion::Cn, &login_url).await;
    let cn_session = session(ServerRegion::Cn, "12");
    cn.login(&cn_session).await.unwrap();
    let metadata = cn
        .fetch_nuverse_version_metadata(&cn_session.lock_api().await)
        .await
        .unwrap();
    assert_eq!(metadata.data_version, "d2");
    assert_eq!(cn.wire_header("X-Data-Version").unwrap(), "d2");
    login_server.abort();

    let (game_url, game_server) = spawn_server(StaticResponse {
        status: 200,
        content_type: "application/octet-stream",
        body: encrypted(json!({"result": "ok"})),
        session_token: None,
    })
    .await;
    let (game, game_root) = make_client(ServerRegion::En, &game_url).await;
    game.sessions.write().push(session(ServerRegion::En, "1"));
    let (value, status) = game.get_game_api("/game", None).await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(value["result"], "ok");
    let (value, status) = game
        .post_game_api_body("/game", &json!({"request": true}), None)
        .await
        .unwrap();
    assert_eq!(status, 200);
    assert_eq!(value["result"], "ok");
    let raw = game
        .get_game_api_raw(
            "/raw",
            RawTimeouts {
                headers: Duration::from_secs(2),
                total: Duration::from_secs(2),
            },
        )
        .await
        .unwrap();
    assert_eq!(raw.status(), StatusCode::OK);
    game_server.abort();

    for root in [cp_root, nuverse_root, cn_root, game_root] {
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn fetches_cp_images_and_nuverse_thumbnail() {
    let (image_url, image_server) = spawn_server(StaticResponse {
        status: 200,
        content_type: "image/png",
        body: vec![1, 2, 3],
        session_token: None,
    })
    .await;
    let (client, root) = make_client(ServerRegion::En, &image_url).await;
    client.sessions.write().push(session(ServerRegion::En, "1"));
    assert_eq!(
        client.get_cp_mysekai_image("/a.png").await.unwrap(),
        vec![1, 2, 3]
    );
    assert_eq!(
        client
            .get_cp_custom_profile_card_thumbnail("b.png")
            .await
            .unwrap(),
        vec![1, 2, 3]
    );
    assert_eq!(
        client.get_cp_custom_music_score("c").await.unwrap(),
        vec![1, 2, 3]
    );
    assert_eq!(
        client
            .get_cp_mysekai_housing_competition_thumbnail("d")
            .await
            .unwrap(),
        vec![1, 2, 3]
    );
    image_server.abort();

    let (error_url, error_server) = spawn_server(StaticResponse {
        status: 404,
        content_type: "text/plain",
        body: Vec::new(),
        session_token: None,
    })
    .await;
    let (error_client, error_root) = make_client(ServerRegion::En, &error_url).await;
    error_client
        .sessions
        .write()
        .push(session(ServerRegion::En, "1"));
    assert!(matches!(
        error_client.get_cp_mysekai_image("x").await,
        Err(AppError::Unknown { status: 404, .. })
    ));
    error_server.abort();

    let (nuverse_url, nuverse_server) = spawn_server(StaticResponse {
        status: 200,
        content_type: "application/octet-stream",
        body: encrypted(json!({"thumbnail": "AQID"})),
        session_token: None,
    })
    .await;
    let (nuverse, nuverse_root) = make_client(ServerRegion::Tw, &nuverse_url).await;
    nuverse
        .sessions
        .write()
        .push(session(ServerRegion::Tw, "1"));
    assert_eq!(
        nuverse.get_nuverse_mysekai_image("1", "2").await.unwrap(),
        vec![1, 2, 3]
    );
    nuverse_server.abort();

    for root in [root, error_root, nuverse_root] {
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn handles_empty_pools_network_errors_and_restore_fallbacks() {
    let (client, root) = make_client(ServerRegion::Tw, "http://127.0.0.1:1").await;
    assert!(matches!(
        client.get_game_api("/x", None).await,
        Err(AppError::NoClientAvailable)
    ));
    assert!(matches!(
        client.post_game_api_body("/x", &json!({}), None).await,
        Err(AppError::NoClientAvailable)
    ));
    assert!(matches!(
        client
            .get_game_api_raw(
                "/x",
                RawTimeouts {
                    headers: Duration::from_millis(1),
                    total: Duration::from_millis(1),
                },
            )
            .await,
        Err(AppError::NoClientAvailable)
    ));
    assert!(matches!(
        client.get_cp_mysekai_image("x").await,
        Err(AppError::NoClientAvailable)
    ));
    assert!(matches!(
        client.get_nuverse_mysekai_image("1", "2").await,
        Err(AppError::NoClientAvailable)
    ));
    assert!(matches!(
        client.recover_cookies().await,
        Err(AppError::CookieExpired)
    ));

    let value = json!({"plain": true});
    assert_eq!(
        client
            .restore_nuverse_api_response("/x", value.clone())
            .unwrap(),
        value
    );
    let packed = client.cryptor().pack(&json!({"master": 1})).unwrap();
    assert_eq!(client.restore_nuverse_master(&packed).unwrap()["master"], 1);

    let bad_session = session(ServerRegion::Tw, "1");
    assert!(client
        .post(&bad_session, "/network", Some(&json!({})), None)
        .await
        .is_err());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn recovery_helpers_relogin_refresh_versions_and_map_errors() {
    let login = json!({
        "sessionToken": "fresh",
        "dataVersion": "new-data",
        "assetVersion": "new-asset"
    });
    let (url, server) = spawn_server(StaticResponse {
        status: 200,
        content_type: "application/octet-stream",
        body: encrypted(login),
        session_token: None,
    })
    .await;
    let (client, root) = make_client(ServerRegion::En, &url).await;
    let account = session(ServerRegion::En, "1");
    account.set_session_token(Some("old".to_string()));
    assert!(client
        .recover_session(&account, &client.sent(&account))
        .await
        .unwrap());
    assert_eq!(account.get_session_token().as_deref(), Some("fresh"));
    // Another request already replaced the token the failed call used:
    // no login, just retry.
    let stale = Sent {
        token: Some("old".to_string()),
        data_version: client.data_version_header(),
    };
    assert!(!client.recover_session(&account, &stale).await.unwrap());
    assert!(!client.recover_upgrade(&account, &stale).await.unwrap());

    account.set_session_token(Some("old-2".to_string()));
    assert!(client
        .recover_upgrade(&account, &client.sent(&account))
        .await
        .unwrap());
    assert_eq!(client.wire_header("X-Data-Version").unwrap(), "new-data");
    // The headers moved on since a call was sent: its 426 needs no login.
    let behind = Sent {
        token: account.get_session_token(),
        data_version: Some("older-data".to_string()),
    };
    assert!(!client.recover_upgrade(&account, &behind).await.unwrap());
    assert!(!client
        .recover(&account, AppError::UpgradeRequired, &behind)
        .await
        .unwrap());

    account.set_session_token(Some("old-3".to_string()));
    assert!(client
        .recover(&account, AppError::SessionError, &client.sent(&account))
        .await
        .unwrap());
    account.set_session_token(Some("old-4".to_string()));
    assert!(client
        .recover(&account, AppError::UpgradeRequired, &client.sent(&account))
        .await
        .unwrap());
    let sent = client.sent(&account);
    assert!(matches!(
        client
            .recover(&account, AppError::ParseError("bad".to_string()), &sent)
            .await,
        Err(AppError::ParseError(_))
    ));
    // Cookies are not required in this region: nothing to refresh.
    assert!(matches!(
        client
            .recover(&account, AppError::CookieExpired, &sent)
            .await,
        Err(AppError::CookieExpired)
    ));
    server.abort();

    let (broken, broken_root) = make_client(ServerRegion::En, "http://127.0.0.1:1").await;
    let broken_session = session(ServerRegion::En, "1");
    let sent = broken.sent(&broken_session);
    assert!(matches!(
        broken.recover_session(&broken_session, &sent).await,
        Err(AppError::SessionError)
    ));
    assert!(matches!(
        broken
            .recover(&broken_session, AppError::SessionError, &sent)
            .await,
        Err(AppError::SessionError)
    ));
    // Logins that never reach the game must not close the gate: on a
    // single route that would keep the region down after the network
    // is back.
    for _ in 0..3 {
        assert!(matches!(
            broken.login(&broken_session).await,
            Err(AppError::NetworkError(_))
        ));
    }
    assert!(!broken.egress.is_gated());
    for path in [root, broken_root] {
        std::fs::remove_dir_all(path).unwrap();
    }
}

// A raw GET bounds its headers and its body separately: a body that
// keeps arriving may take far longer than the header bound, a body that
// stops arriving fails on the stall guard, and a request that never
// answers fails on the header bound.
#[tokio::test]
async fn raw_get_bounds_headers_and_body_progress_separately() {
    use futures::StreamExt;
    let app = Router::new()
        .route(
            "/api/silent",
            axum::routing::get(|| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                StatusCode::OK
            }),
        )
        .route(
            "/api/slow",
            axum::routing::get(|| async {
                let chunks = futures::stream::iter(0..6).then(|_| async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"0123456789abcdef"))
                });
                (
                    [("content-type", "application/octet-stream")],
                    Body::from_stream(chunks),
                )
            }),
        );
    // A rejection whose body never finishes (a 500 is reported with its
    // body; a proxy's 502 would be `InvalidHttpStatus` without one).
    let app = app.route(
        "/api/stalled-error",
        axum::routing::get(|| async {
            let chunks = futures::stream::iter(0..2).then(|i| async move {
                if i == 1 {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"server error"))
            });
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                [("content-type", "text/plain")],
                Body::from_stream(chunks),
            )
        }),
    );
    let (url, server) = spawn_app(app).await;
    let (client, root) = make_client(ServerRegion::En, &url).await;
    client.sessions.write().push(session(ServerRegion::En, "1"));
    let timeouts = RawTimeouts {
        headers: Duration::from_secs(1),
        total: Duration::from_secs(20),
    };
    let dest = root.join("body.bin");

    // The body takes 1.8 s against a 1 s header bound.
    let resp = client.get_game_api_raw("/slow", timeouts).await.unwrap();
    let stall = Some(Duration::from_secs(5));
    let len = crate::client::helper::stream_response_to_file(resp, &dest, stall)
        .await
        .unwrap();
    assert_eq!(len, 96);
    assert_eq!(std::fs::read(&dest).unwrap().len(), 96);

    let resp = client.get_game_api_raw("/slow", timeouts).await.unwrap();
    let stall = Some(Duration::from_millis(20));
    let error = crate::client::helper::stream_response_to_file(resp, &dest, stall)
        .await
        .unwrap_err();
    assert!(matches!(&error, AppError::NetworkError(m) if m.contains("no data")));

    let started = std::time::Instant::now();
    let error = client
        .get_game_api_raw("/silent", timeouts)
        .await
        .unwrap_err();
    assert!(matches!(&error, AppError::NetworkError(m) if m.contains("response headers")));
    // Two attempts of 1 s around the retry pause, not the 20 s total.
    assert!(started.elapsed() < Duration::from_secs(15));

    // The rejection is reported after the header bound, not the total.
    let started = std::time::Instant::now();
    let error = client
        .get_game_api_raw("/stalled-error", timeouts)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, AppError::Unknown { status: 500, body } if body.is_empty()),
        "{error}"
    );
    assert!(started.elapsed() < Duration::from_secs(15));
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

const RAW_TIMEOUTS: RawTimeouts = RawTimeouts {
    headers: Duration::from_secs(5),
    total: Duration::from_secs(20),
};

/// A game call through the decoded (`get_game_api`) or the raw
/// (`get_game_api_raw`) path, reduced to the game status it returned.
async fn call_path(client: &SekaiClient, raw: bool) -> Result<u16, AppError> {
    if raw {
        client
            .get_game_api_raw(PROFILE, RAW_TIMEOUTS)
            .await
            .map(|resp| resp.status().as_u16())
    } else {
        client
            .get_game_api(PROFILE, None)
            .await
            .map(|(_, status)| status)
    }
}

fn outcome(result: &Result<u16, AppError>) -> String {
    match result {
        Ok(status) => format!("ok:{status}"),
        Err(AppError::InvalidHttpStatus(status)) => format!("invalid:{status}"),
        Err(AppError::Unknown { status, body }) => format!("unknown:{status}:{body}"),
        Err(error) => error.kind().to_string(),
    }
}

// Both paths run one recovery driver over one status table: every answer
// ends the same on both, through recovery included (a static host
// answers the relogin like the call). A proxy's 502/504/429 used to be
// `Unknown` on the raw path (no failover) and `InvalidHttpStatus` on the
// decoded one (a target fault); it is `InvalidHttpStatus` on both.
#[tokio::test]
async fn decoded_and_raw_calls_end_alike_for_every_status() {
    let octet = "application/octet-stream";
    let cases = [
        (200, octet, "ok:200"),
        (400, octet, "ok:400"),
        (404, octet, "ok:404"),
        (409, octet, "ok:409"),
        (403, octet, "session_error"),
        (426, octet, "upgrade_required"),
        (503, octet, "under_maintenance"),
        (500, octet, "unknown:500:error"),
        (403, "application/xml", "cookie_expired"),
        (403, "text/html", "unknown:403:error"),
        (503, "text/plain", "under_maintenance"),
        (500, "text/plain", "unknown:500:error"),
        (200, "text/plain", "unknown:200:error"),
        (502, "text/html", "invalid:502"),
        (504, "text/html", "invalid:504"),
        (429, "text/plain", "invalid:429"),
        (502, octet, "invalid:502"),
    ];
    for (status, content_type, expected) in cases {
        let body = if content_type == octet && expected.starts_with("ok:") {
            encrypted(json!({"status": status}))
        } else {
            b"error".to_vec()
        };
        let (url, server) = spawn_server(StaticResponse {
            status,
            content_type,
            body,
            session_token: None,
        })
        .await;
        for raw in [false, true] {
            let (mut client, root) = make_client(ServerRegion::En, &url).await;
            client.upgrade_retry_wait = Duration::from_millis(10);
            client.sessions.write().push(session(ServerRegion::En, "1"));
            let result = call_path(&client, raw).await;
            assert_eq!(
                outcome(&result),
                expected,
                "{status} {content_type} raw={raw}"
            );
            std::fs::remove_dir_all(root).unwrap();
        }
        server.abort();
    }
}

// A 426 whose relogin is refused with 426 waits once for an app version
// update and logs in again, on both paths; behind a closed login gate it
// fails at once without a login. The raw path (CP master splits,
// `/internal/game-stream`) used to give up on the first refused login.
#[tokio::test]
async fn upgrade_recovery_waits_for_an_app_update_unless_the_gate_is_closed() {
    for raw in [false, true] {
        let game = spawn_route(200, 426).await;
        let (mut client, root) = make_client(ServerRegion::En, &game.url).await;
        client.upgrade_retry_wait = Duration::from_millis(200);
        write_accounts(&root, &["10"]);
        client.reload_accounts().await.unwrap();
        assert_eq!(game.logins(), 1);

        // The relogin is refused; the app update lands during the wait.
        game.set_login_status(426);
        let update = async {
            while game.logins() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            game.set_login_status(200);
            game.set_api_status(200);
        };
        let (result, ()) = tokio::join!(call_path(&client, raw), update);
        assert_eq!(result.unwrap(), 200, "raw={raw}");
        assert_eq!(game.logins(), 3, "refused relogin + one after the wait");
        assert!(!client.egress.is_gated());

        // No update comes: the second refusal closes the gate.
        game.set_login_status(426);
        game.set_api_status(426);
        assert!(matches!(
            call_path(&client, raw).await,
            Err(AppError::UpgradeRequired)
        ));
        assert_eq!(game.logins(), 5);
        assert!(client.egress.is_gated(), "raw={raw}");

        // Behind the closed gate: no login and no wait.
        client.upgrade_retry_wait = Duration::from_secs(60);
        let started = std::time::Instant::now();
        assert!(matches!(
            call_path(&client, raw).await,
            Err(AppError::UpgradeRequired)
        ));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(game.logins(), 5, "gated: no login");
        game.task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

// A relogin that runs into maintenance reports maintenance, not the
// rejection it was recovering from (it used to be `SessionError` /
// `UpgradeRequired`): routers return maintenance to the
// caller instead of failing over to a node (the standby) that would be
// in maintenance too. Every other relogin failure keeps the rejection's
// class (`SessionError` / `UpgradeRequired`), which routers fail over on.
#[tokio::test]
async fn a_relogin_into_maintenance_reports_maintenance_on_both_paths() {
    for raw in [false, true] {
        let game = spawn_route(200, 403).await;
        let (client, root) = make_client(ServerRegion::En, &game.url).await;
        write_accounts(&root, &["10"]);
        client.reload_accounts().await.unwrap();

        game.set_login_status(503);
        for api_status in [403, 426] {
            game.set_api_status(api_status);
            assert!(
                matches!(
                    call_path(&client, raw).await,
                    Err(AppError::UnderMaintenance)
                ),
                "{api_status} raw={raw}"
            );
        }
        assert!(!client.egress.is_gated(), "maintenance closes no gate");
        // So does the login before a session's next use (a standby's
        // first use, a session kept through a failed reload).
        game.set_api_status(200);
        client.get_session().unwrap().invalidate();
        assert!(matches!(
            call_path(&client, raw).await,
            Err(AppError::UnderMaintenance)
        ));
        game.set_login_status(200);
        assert_eq!(call_path(&client, raw).await.unwrap(), 200);

        // A relogin refused for another reason keeps the failover class.
        game.set_login_status(500);
        game.set_api_status(403);
        assert!(matches!(
            call_path(&client, raw).await,
            Err(AppError::SessionError)
        ));
        game.set_api_status(426);
        assert!(matches!(
            call_path(&client, raw).await,
            Err(AppError::UpgradeRequired)
        ));
        game.task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

// The relogin after the 426 recovery's wait for an app update runs into
// maintenance: maintenance, on both paths (`retry_upgrade_login`), not the
// `UpgradeRequired` a router would fail over on.
#[tokio::test]
async fn a_relogin_after_the_app_update_wait_into_maintenance_reports_maintenance() {
    for raw in [false, true] {
        let game = spawn_route(200, 426).await;
        let (mut client, root) = make_client(ServerRegion::En, &game.url).await;
        client.upgrade_retry_wait = Duration::from_millis(200);
        write_accounts(&root, &["10"]);
        client.reload_accounts().await.unwrap();

        // The relogin is refused with 426; maintenance starts during the
        // wait.
        game.set_login_status(426);
        let maintenance = async {
            while game.logins() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            game.set_login_status(503);
        };
        let (result, ()) = tokio::join!(call_path(&client, raw), maintenance);
        assert!(
            matches!(result, Err(AppError::UnderMaintenance)),
            "raw={raw}: {result:?}"
        );
        assert_eq!(game.logins(), 3, "refused relogin + one after the wait");
        assert!(!client.egress.is_gated(), "maintenance closes no gate");
        game.task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// A game host whose every answer has `status` / `content_type` and a body
/// that breaks off after its first chunk (`broken`) or stalls there.
async fn spawn_unreadable_body(status: u16, content_type: &'static str, broken: bool) -> String {
    use futures::StreamExt;
    let app = Router::new().fallback(move || async move {
        let chunks = futures::stream::iter(0..2).then(move |i| async move {
            if i == 0 {
                return Ok(bytes::Bytes::from_static(b"partial"));
            }
            // Long enough for the headers and the first chunk to go out.
            let pause = if broken { 200 } else { 60_000 };
            tokio::time::sleep(Duration::from_millis(pause)).await;
            Err(std::io::Error::other("connection lost"))
        });
        AxumResponse::builder()
            .status(status)
            .header("content-type", content_type)
            .body(Body::from_stream(chunks))
            .unwrap()
    });
    spawn_app(app).await.0
}

// A rejection whose body cannot be read ends as its status says, on both
// paths: the decoded path used to read the body first and turn a failed
// read into a `NetworkError` (a target fault, so a 503 failed over), while
// the raw path classified the status. A stalled body is given up after the
// rejection bound, not the request's total.
#[tokio::test]
async fn rejections_with_unreadable_bodies_end_alike_on_both_paths() {
    let octet = "application/octet-stream";
    let cases = [
        (503, octet, "under_maintenance"),
        (403, octet, "session_error"),
        (426, octet, "upgrade_required"),
        (500, "text/plain", "unknown:500:"),
        (403, "text/html", "unknown:403:"),
    ];
    for broken in [true, false] {
        for (status, content_type, expected) in cases {
            let url = spawn_unreadable_body(status, content_type, broken).await;
            for raw in [false, true] {
                let (mut client, root) = make_client(ServerRegion::En, &url).await;
                client.upgrade_retry_wait = Duration::from_millis(10);
                client.rejection_body_wait = Duration::from_millis(300);
                client.sessions.write().push(session(ServerRegion::En, "1"));
                let started = std::time::Instant::now();
                let result = call_path(&client, raw).await;
                assert_eq!(
                    outcome(&result),
                    expected,
                    "{status} {content_type} raw={raw} broken={broken}: {result:?}"
                );
                assert!(started.elapsed() < Duration::from_secs(20), "bounded");
                std::fs::remove_dir_all(root).unwrap();
            }
        }
    }
    // An answer whose body breaks off has nothing to decode: a network
    // error on the decoded path (the raw path hands the body on unread).
    let url = spawn_unreadable_body(200, octet, true).await;
    let (client, root) = make_client(ServerRegion::En, &url).await;
    client.sessions.write().push(session(ServerRegion::En, "1"));
    assert!(matches!(
        call_path(&client, false).await,
        Err(AppError::NetworkError(_))
    ));
    assert_eq!(call_path(&client, true).await.unwrap(), 200);
    std::fs::remove_dir_all(root).unwrap();
}

// Behind a gate closed on a 426 the version check fails at once: it sends
// no login, is counted once as `gated`, and does not re-read the version
// file (no login was refused, so there is no 426 to recover from).
#[tokio::test]
async fn a_version_check_behind_a_gate_closed_on_426_reads_nothing() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let game = spawn_route(426, 200).await;
    let (client, root) = make_client(ServerRegion::En, &game.url).await;
    // The identity is applied before the gate closes (a new one reopens it).
    client.refresh_version().await.unwrap();
    write_accounts(&root, &["10", "11"]);
    client.reload_accounts().await.unwrap();
    assert!(client.egress.is_gated(), "uniform 426 closes the gate");
    let logins = game.logins();
    std::fs::write(
        root.join("version.json"),
        r#"{"appVersion":"9.9.9","appHash":"new","dataVersion":"data","assetVersion":"asset"}"#,
    )
    .unwrap();

    let session = client.get_session().unwrap();
    assert!(matches!(
        client.probe_login(&session).await,
        Err(AppError::UpgradeRequired)
    ));
    assert_eq!(game.logins(), logins, "no login behind the gate");
    assert_eq!(
        capture.counter(
            names::VERSION_PROBE_LOGINS,
            &[("region", "en"), ("result", "gated")]
        ),
        1,
        "one refusal, not a second one after a re-read"
    );
    assert_eq!(
        client.wire_header("X-App-Version").as_deref(),
        Some("6.0.2"),
        "the version file was not re-read"
    );
    game.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn credential_logins_check_their_status_first() {
    use super::login::credential_login_status;
    assert!(credential_login_status(200).is_ok());
    assert!(matches!(
        credential_login_status(426),
        Err(AppError::UpgradeRequired)
    ));
    assert!(matches!(
        credential_login_status(503),
        Err(AppError::UnderMaintenance)
    ));
    for status in [400, 403, 404, 409, 500, 502] {
        assert!(
            matches!(credential_login_status(status), Err(AppError::InvalidHttpStatus(s)) if s == status),
            "{status}"
        );
    }
}

#[test]
fn account_watcher_helpers_classify_and_debounce_events() {
    assert!(is_account_change(&notify::EventKind::Create(
        CreateKind::File
    )));
    assert!(is_account_change(&notify::EventKind::Modify(
        ModifyKind::Any
    )));
    assert!(is_account_change(&notify::EventKind::Remove(
        RemoveKind::File
    )));
    assert!(!is_account_change(&notify::EventKind::Access(
        notify::event::AccessKind::Any
    )));

    let (sender, receiver) = std::sync::mpsc::channel();
    sender
        .send(Ok(notify::Event::new(notify::EventKind::Access(
            notify::event::AccessKind::Any,
        ))))
        .unwrap();
    sender
        .send(Ok(notify::Event::new(notify::EventKind::Modify(
            ModifyKind::Any,
        ))))
        .unwrap();
    assert!(wait_for_account_change(&receiver, "TEST"));
    drop(sender);
    assert!(!wait_for_account_change(&receiver, "TEST"));

    let (sender, receiver) = std::sync::mpsc::channel::<notify::Result<notify::Event>>();
    assert!(wait_for_quiet_directory(
        &receiver,
        Duration::from_millis(1)
    ));
    sender
        .send(Ok(notify::Event::new(notify::EventKind::Any)))
        .unwrap();
    drop(sender);
    assert!(!wait_for_quiet_directory(
        &receiver,
        Duration::from_millis(1)
    ));

    let header = HeaderValue::from_static("test");
    assert_eq!(header.to_str().unwrap(), "test");
}

/// Requests a stub game host received: path and headers.
type Recorded = Arc<Mutex<Vec<(String, axum::http::HeaderMap)>>>;

/// A game host that records every request and answers 200 with
/// `content_type` / `body`, rotating the session token to `rotated`.
async fn spawn_recorder(
    content_type: &'static str,
    body: Vec<u8>,
) -> (String, Recorded, tokio::task::JoinHandle<()>) {
    let recorded: Recorded = Arc::default();
    let app = {
        let recorded = recorded.clone();
        Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
                recorded.lock().push((uri.path().to_string(), headers));
                let response = AxumResponse::builder()
                    .status(200)
                    .header("content-type", content_type)
                    .header("x-session-token", "rotated")
                    .body(Body::from(body.clone()))
                    .unwrap();
                async move { response }
            },
        )
    };
    let (url, task) = spawn_app(app).await;
    (url, recorded, task)
}

fn values(headers: &axum::http::HeaderMap, name: &str) -> Vec<String> {
    headers
        .get_all(name)
        .iter()
        .map(|value| value.to_str().unwrap().to_string())
        .collect()
}

fn game_request(
    exchange: Exchange,
    url: String,
    device_id: Option<&'static str>,
    token: Option<&'static str>,
) -> GameRequest<'static> {
    GameRequest {
        exchange,
        method: reqwest::Method::POST,
        url,
        device_id,
        token,
        query: None,
        body: None,
        timeout: None,
        header_timeout: None,
    }
}

// Every request to the game host is built in one place: the identity
// headers (only the app identity on a metadata read), the configured
// headers, the account's device id, the session token and a fresh
// request id; the rotated token is stored except on a login by
// credential (a Provider login).
#[tokio::test]
async fn the_transport_applies_headers_and_rotates_tokens_per_exchange() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let (url, recorded, server) = spawn_recorder("application/octet-stream", Vec::new()).await;
    let (client, root) = make_client(ServerRegion::Tw, &url).await;
    client.version_state().load().await.unwrap();
    {
        let mut headers = client.headers.lock();
        headers.insert("x-request-id".to_string(), "configured".to_string());
        headers.insert("device_id".to_string(), "configured-device".to_string());
        headers.insert("x-asset-version".to_string(), "configured".to_string());
    }
    let account = session(ServerRegion::Tw, "1");
    let transport = client.transport();
    let (epoch, route) = transport.active_route();
    let cases = [
        (Exchange::Api, None, Some("t")),
        (Exchange::Image, None, Some("t")),
        (Exchange::Metadata, Some("provider-device"), Some("t")),
        (Exchange::Login, None, Some("t")),
        (
            Exchange::CredentialLogin,
            Some("provider-device"),
            Some("t"),
        ),
    ];
    for (exchange, device_id, token) in cases {
        account.set_session_token(Some("t".to_string()));
        let request = game_request(exchange, transport.url("/api/x"), device_id, token);
        transport
            .send(route, Some(epoch), &account, request)
            .await
            .unwrap();
        let (path, headers) = recorded.lock().pop().unwrap();
        assert_eq!(path, "/api/x");
        let label = format!("{exchange:?} {device_id:?}");
        assert_eq!(values(&headers, "x-app-version"), ["6.0.2"], "{label}");
        assert_eq!(values(&headers, "x-app-hash"), ["hash"], "{label}");
        if exchange == Exchange::Metadata {
            assert!(values(&headers, "x-data-version").is_empty(), "{label}");
            assert!(values(&headers, "x-asset-version").is_empty(), "{label}");
        } else {
            assert_eq!(values(&headers, "x-data-version"), ["data"], "{label}");
            // A configured lower-case identity header is sent as well,
            // exactly as before the transport existed.
            assert_eq!(
                values(&headers, "x-asset-version"),
                ["asset", "configured"],
                "{label}"
            );
        }
        assert_eq!(values(&headers, "x-test"), ["yes"], "{label}");
        let request_id = values(&headers, "x-request-id");
        assert_eq!(request_id.len(), 1, "{label}");
        assert!(Uuid::parse_str(&request_id[0]).is_ok(), "{label}");
        assert_eq!(
            values(&headers, "device_id"),
            [device_id.unwrap_or("configured-device")],
            "{label}"
        );
        let credential_login = exchange == Exchange::CredentialLogin;
        let expected_token: &[&str] = if credential_login { &[] } else { &["t"] };
        assert_eq!(
            values(&headers, "x-session-token"),
            expected_token,
            "{label}"
        );
        let expected_after = if credential_login { "t" } else { "rotated" };
        assert_eq!(
            account.get_session_token().as_deref(),
            Some(expected_after),
            "{label}"
        );
    }
    for (exchange, count) in [("api", 1), ("image", 1), ("metadata", 1), ("login", 2)] {
        assert_eq!(
            capture.counter(
                names::GAME_HTTP_REQUESTS,
                &[
                    ("region", "tw"),
                    ("route", "default"),
                    ("exchange", exchange),
                    ("result", "2xx"),
                ],
            ),
            count,
            "{exchange}"
        );
    }
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// No HTTP answer is counted by its cause; a timeout on the headers is
// its own result.
#[tokio::test]
async fn the_transport_counts_failed_exchanges() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let slow = Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        StatusCode::OK
    });
    let (slow_url, slow_server) = spawn_app(slow).await;
    let (client, root) = make_client(ServerRegion::En, &slow_url).await;
    let account = session(ServerRegion::En, "1");
    let transport = client.transport();
    let (epoch, route) = transport.active_route();
    let mut request = game_request(Exchange::Api, transport.url("/api/x"), None, None);
    request.header_timeout = Some(Duration::from_millis(50));
    assert!(matches!(
        transport.send(route, Some(epoch), &account, request).await,
        Err(SendFailure::HeaderTimeout)
    ));
    let request = game_request(Exchange::Login, "http://127.0.0.1:1/x".into(), None, None);
    assert!(matches!(
        transport.send(route, None, &account, request).await,
        Err(SendFailure::Network(_))
    ));
    for (exchange, result) in [("api", "header_timeout"), ("login", "network_error")] {
        assert_eq!(
            capture.counter(
                names::GAME_HTTP_REQUESTS,
                &[("region", "en"), ("exchange", exchange), ("result", result)],
            ),
            1,
            "{exchange}"
        );
    }
    slow_server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A CP image is a game call like any other: it waits for the account's
// api lock, sends the token as it is when the lock is taken and stores
// the one the response rotates.
#[tokio::test]
async fn cp_images_take_the_api_lock_and_follow_token_rotation() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let (url, recorded, server) = spawn_recorder("image/png", vec![1, 2, 3]).await;
    let (client, root) = make_client(ServerRegion::Jp, &url).await;
    let client = Arc::new(client);
    let account = session(ServerRegion::Jp, "1");
    account.set_session_token(Some("old".to_string()));
    client.sessions.write().push(account.clone());

    let guard = account.lock_api().await;
    let pending = tokio::spawn({
        let client = client.clone();
        async move { client.get_cp_mysekai_image("/a.png").await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        recorded.lock().is_empty(),
        "nothing is sent while another call holds the account"
    );
    // The call in front rotated the token before releasing the lock.
    account.set_session_token(Some("current".to_string()));
    drop(guard);
    assert_eq!(pending.await.unwrap().unwrap(), vec![1, 2, 3]);
    client.get_cp_custom_music_score("c").await.unwrap();

    let sent: Vec<(String, Vec<String>)> = recorded
        .lock()
        .iter()
        .map(|(path, headers)| (path.clone(), values(headers, "x-session-token")))
        .collect();
    assert_eq!(
        sent,
        [
            (
                "/image/mysekai-photo/a.png".to_string(),
                vec!["current".to_string()]
            ),
            (
                "/blob/custom-music-score/full/c".to_string(),
                vec!["rotated".to_string()]
            ),
        ]
    );
    assert_eq!(account.get_session_token().as_deref(), Some("rotated"));
    assert_eq!(
        capture.counter(
            names::GAME_HTTP_REQUESTS,
            &[("region", "jp"), ("exchange", "image"), ("result", "2xx")],
        ),
        2
    );
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// CP images report their outcome to the egress pool like game calls: a
// route that never answers them is evaluated and left.
#[tokio::test]
async fn cp_image_network_failures_fail_over_the_egress_route() {
    let dead_url = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let standby = spawn_route(200, 200).await;
    let (client, root) =
        make_egress_client(&[("primary", &dead_url), ("standby", &standby.url)]).await;
    let sessions = vec![
        session(ServerRegion::En, "10"),
        session(ServerRegion::En, "11"),
    ];
    for session in &sessions {
        session.set_session_token(Some("token".to_string()));
    }
    *client.sessions.write() = sessions;

    for _ in 0..2 {
        assert!(matches!(
            client.get_cp_mysekai_image("a.png").await,
            Err(AppError::NetworkError(_))
        ));
    }
    assert_eq!(client.egress.active_name(), "standby");
    assert!(!client.egress.is_gated());
    for _ in 0..2 {
        client.get_cp_mysekai_image("a.png").await.unwrap();
    }
    assert_eq!(
        standby.logins(),
        2,
        "each session logged in on the new route"
    );
    standby.task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A request that cannot be built was never sent: it is not counted as
// a network error (or at all), and nothing reaches the game host.
#[tokio::test]
async fn the_transport_does_not_count_a_request_it_could_not_build() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let (url, recorded, server) = spawn_recorder("application/octet-stream", Vec::new()).await;
    let (client, root) = make_client(ServerRegion::Kr, &url).await;
    client
        .headers
        .lock()
        .insert("bad header".to_string(), "x".to_string());
    let account = session(ServerRegion::Kr, "1");
    let transport = client.transport();
    let (epoch, route) = transport.active_route();
    let request = game_request(Exchange::Api, transport.url("/api/x"), None, None);
    assert!(matches!(
        transport.send(route, Some(epoch), &account, request).await,
        Err(SendFailure::Network(_))
    ));
    assert!(recorded.lock().is_empty());
    assert_eq!(
        capture.counter(names::GAME_HTTP_REQUESTS, &[("region", "kr")]),
        0
    );
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

/// A game host that answers game calls (`/api/...`) at once and images
/// after `image_delay`, counting the image requests it receives.
async fn spawn_slow_images(
    image_delay: Duration,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let images: Arc<AtomicUsize> = Arc::default();
    let app = {
        let images = images.clone();
        Router::new().fallback(move |uri: axum::http::Uri| {
            let images = images.clone();
            async move {
                if !uri.path().starts_with("/api/") {
                    images.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(image_delay).await;
                }
                AxumResponse::builder()
                    .status(200)
                    .header("content-type", "image/png")
                    .body(Body::from(vec![1u8]))
                    .unwrap()
            }
        })
    };
    let (url, task) = spawn_app(app).await;
    (url, images, task)
}

async fn wait_for_image(images: &AtomicUsize) {
    while images.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// The public image routes take no auth, so any number of images can be
// asked for at once. However many are queued on an account, a game call
// on it waits behind at most one of them.
#[tokio::test]
async fn queued_cp_images_cannot_starve_game_calls() {
    let delay = Duration::from_millis(300);
    let (url, images, server) = spawn_slow_images(delay).await;
    let (client, root) = make_client(ServerRegion::Jp, &url).await;
    let client = Arc::new(client);
    let account = session(ServerRegion::Jp, "1");
    account.set_session_token(Some("token".to_string()));
    client.sessions.write().push(account.clone());

    let fetches: Vec<_> = (0..8)
        .map(|i| {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .get_cp_custom_profile_card_thumbnail(&format!("{i}"))
                    .await
            })
        })
        .collect();
    wait_for_image(&images).await;
    let started = std::time::Instant::now();
    let response = client.get(&account, "/system", None).await.unwrap();
    let waited = started.elapsed();
    assert_eq!(response.status(), 200);
    // Behind all eight images it would wait about 8 x 300 ms.
    assert!(
        waited < delay * 3,
        "the game call waited {waited:?} behind queued images"
    );
    for fetch in fetches {
        assert_eq!(fetch.await.unwrap().unwrap(), vec![1]);
    }
    assert_eq!(images.load(Ordering::SeqCst), 8);
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A stalled image holds the account for its header bound only, once: it
// is not retried, so a game call queued behind it is not held up for a
// second attempt and the pause between.
#[tokio::test]
async fn a_stalled_cp_image_holds_the_account_once_for_its_header_bound() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let (url, images, server) = spawn_slow_images(Duration::from_secs(30)).await;
    let (mut client, root) = make_client(ServerRegion::En, &url).await;
    client.image_header_timeout = Duration::from_millis(300);
    let client = Arc::new(client);
    let account = session(ServerRegion::En, "1");
    account.set_session_token(Some("token".to_string()));
    client.sessions.write().push(account.clone());

    let fetch = tokio::spawn({
        let client = client.clone();
        async move { client.get_cp_custom_music_score("c").await }
    });
    wait_for_image(&images).await;
    let started = std::time::Instant::now();
    let response = client.get(&account, "/system", None).await.unwrap();
    let waited = started.elapsed();
    assert_eq!(response.status(), 200);
    // A retried image would hold it 300 ms + 1 s + 300 ms.
    assert!(
        waited < Duration::from_millis(900),
        "the game call waited {waited:?} behind a stalled image"
    );
    assert!(matches!(
        fetch.await.unwrap(),
        Err(AppError::NetworkError(_))
    ));
    assert_eq!(images.load(Ordering::SeqCst), 1, "an image is tried once");
    assert_eq!(
        capture.counter(
            names::GAME_HTTP_REQUESTS,
            &[
                ("region", "en"),
                ("exchange", "image"),
                ("result", "header_timeout"),
            ],
        ),
        1
    );
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}
