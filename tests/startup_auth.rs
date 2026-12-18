//! The API binary wires its auth from the `auth` section (`docs/auth.md`):
//! an enabled but unusable scheme stops the start before any login; open
//! mode, simple JWT and Hydra each answer as configured; `/health` reports
//! open mode and the Hydra keys.

use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::{Jwk, PublicKeyUse};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

const KEY: &str = "00112233445566778899aabbccddeeff";
const IV: &str = "ffeeddccbbaa99887766554433221100";
const ISSUER: &str = "https://portal.example/";

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "haruki-startup-auth-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(dir.join("accounts")).unwrap();
    dir
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A "game server" that only counts connections: any login reaches it.
fn counting_game_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (url, hits)
}

/// Start the API on `config`; its output goes to `dir/out.log` (a pipe
/// nobody reads could fill up and stall a server that keeps running).
fn spawn_api(dir: &Path, config: &str) -> Child {
    let file = dir.join("haruki-sekai-configs.yaml");
    std::fs::write(&file, config).unwrap();
    let log = std::fs::File::create(dir.join("out.log")).unwrap();
    Command::new(env!("CARGO_BIN_EXE_haruki-sekai-api"))
        .current_dir(dir)
        .env("CONFIG_PATH", &file)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap()
}

fn output_of(dir: &Path) -> String {
    let mut output = String::new();
    std::fs::File::open(dir.join("out.log"))
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    output
}

#[test]
fn an_enabled_but_unusable_scheme_stops_the_start_before_any_login() {
    for (tag, auth, expected) in [
        (
            "simple",
            "auth: {simple_jwt: {enabled: true}}",
            "backend.sekai_user_jwt_signing_key: is empty while auth.simple_jwt.enabled is true",
        ),
        (
            "hydra",
            "auth: {hydra: {enabled: true, audience: sekai-api}}",
            "auth.hydra.issuer: is empty",
        ),
    ] {
        let dir = temp_dir(tag);
        let (game_url, hits) = counting_game_server();
        std::fs::write(
            dir.join("version.json"),
            r#"{"appVersion":"1","appHash":"h","dataVersion":"d","assetVersion":"a"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("accounts/account.json"),
            r#"{"userId":"1","deviceId":"device","credential":"credential"}"#,
        )
        .unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let config = format!(
            r#"backend:
  host: 127.0.0.1
  port: {port}
{auth}
servers:
  jp:
    enabled: true
    api_url: "{game_url}"
    aes_key_hex: "{KEY}"
    aes_iv_hex: "{IV}"
    account_dir: "{accounts}"
    version_path: "{version}"
"#,
            port = free_port(),
            accounts = path("accounts"),
            version = path("version.json"),
        );
        let mut child = spawn_api(&dir, &config);
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                child.kill().ok();
                panic!("{tag}: the API kept running with {auth}");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let output = output_of(&dir);
        assert!(!status.success(), "{tag}: {output}");
        assert!(output.contains(expected), "{tag}: {output}");
        assert!(
            !output.contains("Initializing JP server"),
            "{tag}: no client was initialised: {output}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0, "{tag}: nothing logged in");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// A running API on `config` (no region: every authenticated route reaches
/// the auth layer and nothing else); killed on drop.
struct RunningApi {
    child: Child,
    base: String,
    dir: PathBuf,
}

impl RunningApi {
    async fn start(tag: &str, config: impl Fn(&Path) -> String) -> Self {
        let dir = temp_dir(tag);
        let port = free_port();
        let config = format!(
            "backend:\n  host: 127.0.0.1\n  port: {port}\n{}",
            config(&dir)
        );
        let mut child = spawn_api(&dir, &config);
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("{tag}: the API exited ({status}): {}", output_of(&dir));
            }
            if client
                .get(format!("{base}/health"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            if Instant::now() > deadline {
                child.kill().ok();
                panic!("{tag}: the API never answered: {}", output_of(&dir));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Self { child, base, dir }
    }

    async fn get(&self, path: &str, headers: &[(&str, &str)]) -> (u16, String) {
        let mut request = reqwest::Client::new().get(format!("{}{path}", self.base));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.text().await.unwrap())
    }

    async fn health(&self) -> serde_json::Value {
        serde_json::from_str(&self.get("/health", &[]).await.1).unwrap()
    }
}

impl Drop for RunningApi {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

const MISSING: &str = r#"{"result":"failed","status":401,"message":"Missing token"}"#;

#[tokio::test]
async fn open_mode_is_public_and_reported() {
    let api = RunningApi::start("open", |_| String::new()).await;
    let health = api.health().await;
    assert_eq!(health["auth"], serde_json::json!({"mode": "open"}));
    let (status, body) = api.get("/api/jp/system", &[]).await;
    assert_ne!(status, 401, "{body}");
}

#[tokio::test]
async fn a_legacy_simple_jwt_config_keeps_requiring_its_token() {
    let api = RunningApi::start("simple", |dir| {
        format!(
            "  sekai_user_jwt_signing_key: signing-key\ndatabase:\n  enabled: true\n  dsn: \"sqlite://{}?mode=rwc\"\n",
            dir.join("users.db").display()
        )
    })
    .await;
    // Simple JWT only: /health is as it always was.
    assert!(api.health().await.get("auth").is_none());
    assert_eq!(
        api.get("/api/jp/system", &[]).await,
        (401, MISSING.to_string())
    );
    let (status, body) = api
        .get("/api/jp/system", &[("x-haruki-sekai-token", "garbage")])
        .await;
    assert_eq!(status, 401);
    assert!(body.contains("Invalid token: "), "{body}");
}

#[tokio::test]
async fn hydra_tokens_are_checked_against_the_issuer_keys() {
    let pkcs8 = aws_lc_rs::signature::EcdsaKeyPair::generate_pkcs8(
        &aws_lc_rs::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &aws_lc_rs::rand::SystemRandom::new(),
    )
    .unwrap();
    let key = EncodingKey::from_ec_der(pkcs8.as_ref());
    let mut jwk = Jwk::from_encoding_key(&key, Algorithm::ES256).unwrap();
    jwk.common.key_id = Some("k1".to_string());
    jwk.common.public_key_use = Some(PublicKeyUse::Signature);
    let jwks = serde_json::json!({"keys": [jwk]}).to_string();
    let app = axum::Router::new().route(
        "/.well-known/jwks.json",
        axum::routing::get(move || {
            let jwks = jwks.clone();
            async move { ([("content-type", "application/json")], jwks) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let api = RunningApi::start("hydra", |dir| {
        format!(
            "auth:\n  hydra:\n    enabled: true\n    issuer: \"{ISSUER}\"\n    \
             jwks_url: \"{issuer_url}/.well-known/jwks.json\"\n    audience: sekai-api\n    \
             region_scope_template: \"sekai:{{region}}\"\n    jwks_cache_path: \"{}\"\n",
            dir.join("jwks/hydra_jwks.json").display()
        )
    })
    .await;
    let health = api.health().await;
    assert_eq!(health["auth"]["mode"], "enforced");
    assert_eq!(health["auth"]["hydra"]["keys"], 1);
    assert_eq!(health["auth"]["hydra"]["source"], "remote");
    assert!(api.dir.join("jwks/hydra_jwks.json").exists());

    let now = jsonwebtoken::get_current_timestamp();
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("k1".to_string());
    let token = |scope: &str| {
        let claims = serde_json::json!({
            "iss": ISSUER, "sub": "u", "aud": ["sekai-api"], "exp": now + 600, "scp": [scope],
            "client_id": "bot-client",
        });
        format!("Bearer {}", encode(&header, &claims, &key).unwrap())
    };
    assert_eq!(
        api.get("/api/jp/system", &[]).await,
        (401, MISSING.to_string())
    );
    // A simple-JWT header is ignored while simple JWT is off.
    assert_eq!(
        api.get("/api/jp/system", &[("x-haruki-sekai-token", "anything")])
            .await,
        (401, MISSING.to_string())
    );
    let (status, body) = api
        .get("/api/jp/system", &[("authorization", &token("sekai:jp"))])
        .await;
    assert!(status != 401 && status != 403, "{status} {body}");
    let (status, body) = api
        .get("/api/en/system", &[("authorization", &token("sekai:jp"))])
        .await;
    assert_eq!(
        (status, body.as_str()),
        (
            403,
            r#"{"result":"failed","status":403,"message":"Not authorized for this server"}"#
        )
    );
}
