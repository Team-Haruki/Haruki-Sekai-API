//! Helpers shared by unit tests of several modules (compiled for tests only).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::{AppState, RequestCoalescer};

/// Keys and values a [`FakeRedis`] holds.
pub(crate) type RedisStore = Arc<parking_lot::Mutex<HashMap<String, String>>>;

/// A Redis stand-in that answers GET and SETEX from a shared map (and OK to
/// the client's connection setup), so code paths that use Redis run for real
/// without a server. Every command is recorded; `failing` makes GET and SETEX
/// answer an error reply, the way a broken Redis would.
pub(crate) struct FakeRedis {
    pub manager: redis::aio::ConnectionManager,
    pub store: RedisStore,
    pub commands: Arc<parking_lot::Mutex<Vec<Vec<String>>>>,
    pub failing: Arc<AtomicBool>,
}

pub(crate) async fn fake_redis() -> FakeRedis {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    let store: RedisStore = Arc::default();
    let commands: Arc<parking_lot::Mutex<Vec<Vec<String>>>> = Arc::default();
    let failing = Arc::new(AtomicBool::new(false));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shared, log, fail) = (store.clone(), commands.clone(), failing.clone());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let (store, log, fail) = (shared.clone(), log.clone(), fail.clone());
            tokio::spawn(async move {
                let (read, mut write) = socket.into_split();
                let mut read = tokio::io::BufReader::new(read);
                let mut line = String::new();
                loop {
                    line.clear();
                    if read.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let count: usize = line.trim().trim_start_matches('*').parse().unwrap();
                    let mut args = Vec::with_capacity(count);
                    for _ in 0..count {
                        line.clear();
                        read.read_line(&mut line).await.unwrap();
                        let len: usize = line.trim().trim_start_matches('$').parse().unwrap();
                        let mut arg = vec![0u8; len + 2];
                        read.read_exact(&mut arg).await.unwrap();
                        arg.truncate(len);
                        args.push(String::from_utf8(arg).unwrap());
                    }
                    let command = args[0].to_ascii_uppercase();
                    let data_command = matches!(command.as_str(), "GET" | "SETEX");
                    if data_command {
                        log.lock().push(args.clone());
                    }
                    let reply = if data_command && fail.load(Ordering::SeqCst) {
                        "-ERR fake redis is down\r\n".to_string()
                    } else {
                        match command.as_str() {
                            "GET" => match store.lock().get(&args[1]) {
                                Some(value) => format!("${}\r\n{}\r\n", value.len(), value),
                                None => "$-1\r\n".to_string(),
                            },
                            "SETEX" => {
                                store.lock().insert(args[1].clone(), args[3].clone());
                                "+OK\r\n".to_string()
                            }
                            _ => "+OK\r\n".to_string(),
                        }
                    };
                    if write.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    let client = redis::Client::open(format!("redis://{address}")).unwrap();
    let manager = redis::aio::ConnectionManager::new(client).await.unwrap();
    FakeRedis {
        manager,
        store,
        commands,
        failing,
    }
}

/// An in-memory users database with the simple-JWT tables and no rows.
pub(crate) async fn auth_db() -> sea_orm::DatabaseConnection {
    use sea_orm::ConnectionTrait;
    let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared(
        "CREATE TABLE sekai_users (id TEXT PRIMARY KEY, credential TEXT NOT NULL, remark TEXT NOT NULL DEFAULT '')",
    )
    .await
    .unwrap();
    db.execute_unprepared(
        "CREATE TABLE sekai_user_servers (user_id TEXT NOT NULL, server TEXT NOT NULL, PRIMARY KEY (user_id, server))",
    )
    .await
    .unwrap();
    db
}

/// An `AppState` with nothing but the parsed `config` YAML.
pub(crate) fn app_state(config_yaml: &str) -> AppState {
    AppState {
        config: serde_yaml::from_str(config_yaml).unwrap(),
        clients: HashMap::new(),
        routers: HashMap::new(),
        syncers: HashMap::new(),
        producers: Default::default(),
        version_states: HashMap::new(),
        db: None,
        master_db: None,
        master_db_pending: Default::default(),
        redis: Default::default(),
        jwt_secret: None,
        auth: Arc::new(crate::auth::Auth::open()),
        coalescer: Arc::new(RequestCoalescer::default()),
    }
}

/// Serve `app` on an ephemeral local port; returns its base URL.
pub(crate) async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

/// A fake peer node whose `/internal/sekai-api` (and every other path)
/// answers a successful envelope carrying `data`, counting the requests it
/// received. Returns its base URL and the counter.
pub(crate) async fn fake_peer(
    data: serde_json::Value,
) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    let app = axum::Router::new().fallback(move || {
        let data = data.clone();
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            let envelope = crate::upstream::InternalApiResponse {
                ok: true,
                status: Some(200),
                data: Some(data),
                kind: None,
                message: None,
            };
            (
                [("content-type", "application/json")],
                serde_json::to_string(&envelope).unwrap(),
            )
        }
    });
    (serve(app).await, hits)
}

/// A region router whose only target is the remote peer at `url`.
pub(crate) fn remote_router(
    region: crate::config::ServerRegion,
    url: &str,
) -> Arc<crate::upstream::RegionRouter> {
    let upstream = crate::config::UpstreamConfig {
        url: url.to_string(),
        token: "peer-token".to_string(),
        priority: 0,
        name: "peer".to_string(),
    };
    Arc::new(
        crate::upstream::RegionRouter::new(
            region,
            None,
            &[upstream],
            crate::upstream::build_internal_http_client().unwrap(),
        )
        .unwrap(),
    )
}

/// Write a Nuverse schema bundle set `<dir>/<name>/` (`manifest.json` with
/// `game_version`, `source_region` and the bundle's sha256, plus
/// `nuverse_schema_bundle.json`) whose one master table `things` restores
/// position 0 as `field`, so tests can tell sets apart ([`restored_field`]).
/// Returns the bundle file's path.
pub(crate) fn write_schema_set(
    dir: &std::path::Path,
    name: &str,
    game_version: &str,
    source_region: &str,
    field: &str,
) -> std::path::PathBuf {
    use sha2::Digest as _;
    let set = dir.join(name);
    std::fs::create_dir_all(&set).unwrap();
    let bundle = serde_json::json!({
        "schemas": [{"type": "record", "name": "Thing", "namespace": "Sekai", "fields": [
            {"name": field, "type": "int", "msgpack_key": 0}
        ]}],
        "master": {"things": "Sekai.Thing"},
        "api": []
    });
    let bytes = serde_json::to_vec_pretty(&bundle).unwrap();
    let path = set.join(crate::client::schema_bundles::BUNDLE_FILE);
    std::fs::write(&path, &bytes).unwrap();
    let manifest = serde_json::json!({
        "gameVersion": game_version,
        "sourceRegion": source_region,
        "provenance": "test",
        "sha256": {"nuverse_schema_bundle.json": hex::encode(sha2::Sha256::digest(&bytes))}
    });
    std::fs::write(
        set.join(crate::client::schema_bundles::MANIFEST_FILE),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    path
}

/// The field a [`write_schema_set`] store restores `things` position 0 as.
pub(crate) fn restored_field(
    store: &Arc<crate::client::nuverse_schema::NuverseSchemaStore>,
) -> String {
    let row = store
        .restore_master_row("things", serde_json::json!([1]))
        .unwrap();
    row.as_object().unwrap().keys().next().unwrap().clone()
}

/// The spans opened while a [`SpanCapture`] subscriber is the default: each
/// span's name and its fields as `(name, value)`, values formatted as the
/// console formatter would see them (strings bare, `Debug` values as is).
#[derive(Clone, Default)]
pub(crate) struct SpanCapture(Arc<parking_lot::Mutex<Vec<CapturedSpan>>>);

#[derive(Debug, Clone)]
pub(crate) struct CapturedSpan {
    pub name: &'static str,
    pub fields: Vec<(String, String)>,
}

impl CapturedSpan {
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Default)]
struct FieldList(Vec<(String, String)>);

impl tracing::field::Visit for FieldList {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.push((field.name().to_string(), value.to_string()));
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0
            .push((field.name().to_string(), format!("{value:?}")));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SpanCapture {
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut fields = FieldList::default();
        attrs.record(&mut fields);
        self.0.lock().push(CapturedSpan {
            name: attrs.metadata().name(),
            fields: fields.0,
        });
    }
}

impl SpanCapture {
    /// Make this capture the current thread's default subscriber (every
    /// level enabled) until the guard drops. A current-thread tokio test
    /// polls everything on this thread.
    pub fn install(&self) -> tracing::subscriber::DefaultGuard {
        use tracing_subscriber::layer::SubscriberExt as _;
        tracing::subscriber::set_default(tracing_subscriber::registry().with(self.clone()))
    }

    pub fn spans(&self) -> Vec<CapturedSpan> {
        self.0.lock().clone()
    }
}

/// One recorded request as the golden transcripts pin it: method, path and
/// query, every header but `host` (sorted; the random `x-request-id` as
/// `*`), and the first 16 hex digits of the body's SHA-256 (`-` when empty).
pub(crate) fn describe_request(
    method: &axum::http::Method,
    uri: &axum::http::Uri,
    headers: &axum::http::HeaderMap,
    body: &[u8],
) -> String {
    use sha2::{Digest, Sha256};
    let mut lines = vec![format!(
        "{} {}",
        method,
        uri.path_and_query().map(|p| p.as_str()).unwrap_or("")
    )];
    let mut header_lines: Vec<String> = headers
        .iter()
        .filter(|(name, _)| name.as_str() != "host")
        .map(|(name, value)| {
            if name.as_str() == "x-request-id" {
                format!("  {name}: *")
            } else {
                format!("  {name}: {}", value.to_str().unwrap())
            }
        })
        .collect();
    header_lines.sort();
    lines.extend(header_lines);
    lines.push(if body.is_empty() {
        "  body: -".to_string()
    } else {
        format!("  body: {}", &hex::encode(Sha256::digest(body))[..16])
    });
    lines.join("\n")
}
