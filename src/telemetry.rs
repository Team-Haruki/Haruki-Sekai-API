//! Prometheus metrics.
//!
//! Every metric goes through the `metrics` facade; each serving binary
//! installs one Prometheus recorder at startup ([`install`]) and exposes it on
//! `GET /metrics` ([`router`]). Without an installed recorder (tests, the CLI
//! tools) the macros are no-ops.
//!
//! Labels are small, bounded sets only: region, route/target/ingest-target
//! names from the config, error kinds, fixed endpoint and cache kinds. Never
//! a user id, uid, token or free-form path. `docs/metrics.md` lists every
//! metric; keep it in sync with the names below.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;

use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use metrics::{counter, gauge, histogram};
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use parking_lot::Mutex;

use crate::config::ServerRegion;
use crate::error::AppError;

/// Metric names. `docs/metrics.md` documents each one.
pub mod names {
    pub const BUILD_INFO: &str = "haruki_sekai_build_info";

    pub const LOGIN_ATTEMPTS: &str = "haruki_sekai_login_attempts_total";
    pub const LOGIN_SUCCESS: &str = "haruki_sekai_login_success_total";
    pub const LOGIN_FAILURES: &str = "haruki_sekai_login_failures_total";
    pub const LOGIN_GATE_REJECTIONS: &str = "haruki_sekai_login_gate_rejections_total";
    pub const VERSION_PROBE_LOGINS: &str = "haruki_sekai_version_probe_logins_total";
    pub const RELOGINS: &str = "haruki_sekai_relogins_total";
    pub const FUTILE_RECOVERIES: &str = "haruki_sekai_futile_recoveries_total";
    pub const SESSIONS: &str = "haruki_sekai_sessions";

    pub const EGRESS_GATE_CLOSED: &str = "haruki_sekai_egress_gate_closed";
    pub const EGRESS_GATE_CLOSURES: &str = "haruki_sekai_egress_gate_closures_total";
    pub const EGRESS_ACTIVE_ROUTE: &str = "haruki_sekai_egress_active_route";
    pub const EGRESS_SWITCHES: &str = "haruki_sekai_egress_switches_total";
    pub const EGRESS_PROBES: &str = "haruki_sekai_egress_probes_total";

    pub const API_LOCK_WAIT: &str = "haruki_sekai_api_lock_wait_seconds";
    pub const API_LOCK_WAITERS: &str = "haruki_sekai_api_lock_waiters";
    pub const GAME_API_REQUESTS: &str = "haruki_sekai_game_api_requests_total";
    pub const GAME_API_DURATION: &str = "haruki_sekai_game_api_duration_seconds";

    pub const ROUTER_REQUESTS: &str = "haruki_sekai_router_requests_total";
    pub const ROUTER_FALLBACKS: &str = "haruki_sekai_router_fallbacks_total";
    pub const ROUTER_BREAKER_STATE: &str = "haruki_sekai_router_breaker_state";
    pub const ROUTER_BREAKER_OPENS: &str = "haruki_sekai_router_breaker_opens_total";

    pub const API_CACHE_REQUESTS: &str = "haruki_sekai_api_cache_requests_total";
    pub const API_CACHE_COALESCED: &str = "haruki_sekai_api_cache_coalesced_total";

    pub const MASTER_RUNS: &str = "haruki_sekai_master_runs_total";
    pub const MASTER_LAST_RUN: &str = "haruki_sekai_master_last_run_timestamp_seconds";
    pub const MASTER_LAST_RESULT: &str = "haruki_sekai_master_last_result";
    pub const MASTER_RUN_DURATION: &str = "haruki_sekai_master_run_duration_seconds";
    pub const MASTER_DATA_VERSION: &str = "haruki_sekai_master_data_version_info";
    pub const MASTER_DOWNLOAD_BYTES: &str = "haruki_sekai_master_download_bytes_total";

    pub const REGISTRY_PUBLISHES: &str = "haruki_sekai_registry_publishes_total";
    pub const REGISTRY_LAST_PUBLISH: &str = "haruki_sekai_registry_last_publish_timestamp_seconds";
    pub const REGISTRY_BLOB_READ_ERRORS: &str = "haruki_sekai_registry_blob_read_errors_total";

    pub const INGEST_RUNS: &str = "haruki_sekai_ingest_runs_total";
    pub const INGEST_ROWS_WRITTEN: &str = "haruki_sekai_ingest_rows_written_total";
    pub const INGEST_RUN_DURATION: &str = "haruki_sekai_ingest_run_duration_seconds";
    pub const INGEST_LAST_RUN: &str = "haruki_sekai_ingest_last_run_timestamp_seconds";

    pub const NUVERSE_UNMAPPED_MASTER_KEYS: &str =
        "haruki_sekai_nuverse_unmapped_master_keys_total";
    pub const NUVERSE_UNMAPPED_POSITIONS: &str =
        "haruki_sekai_nuverse_unmapped_array_positions_total";
}

/// Buckets of request-scale histograms (game calls, lock waits).
const LATENCY_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];
/// Buckets of run-scale histograms (master production, ingest).
const RUN_BUCKETS: &[f64] = &[0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0];
/// How often the recorder drains histogram samples into its buckets.
const UPKEEP_INTERVAL: Duration = Duration::from_secs(5);

static HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

fn builder() -> PrometheusBuilder {
    let mut builder = PrometheusBuilder::new();
    for (name, buckets) in [
        (names::GAME_API_DURATION, LATENCY_BUCKETS),
        (names::API_LOCK_WAIT, LATENCY_BUCKETS),
        (names::MASTER_RUN_DURATION, RUN_BUCKETS),
        (names::INGEST_RUN_DURATION, RUN_BUCKETS),
    ] {
        builder = builder
            .set_buckets_for_metric(Matcher::Full(name.to_string()), buckets)
            .expect("bucket lists are non-empty");
    }
    builder
}

/// Install the process-wide Prometheus recorder (once; later calls return the
/// same handle) and start its upkeep task. Needs a Tokio runtime. `binary`
/// labels `haruki_sekai_build_info`.
pub fn install(binary: &'static str) -> PrometheusHandle {
    let handle = HANDLE.get_or_init(|| {
        let recorder = builder().build_recorder();
        let handle = recorder.handle();
        if metrics::set_global_recorder(recorder).is_err() {
            tracing::warn!("A metrics recorder was already installed; /metrics stays empty");
        }
        let upkeep = handle.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(UPKEEP_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                upkeep.run_upkeep();
            }
        });
        handle
    });
    gauge!(names::BUILD_INFO, "binary" => binary, "version" => env!("CARGO_PKG_VERSION")).set(1.0);
    handle.clone()
}

/// The `/metrics` token: `primary` (`backend.internal_token`) when set, else
/// the role's own admin token. Empty means `/metrics` answers 404.
pub fn metrics_token(primary: &str, fallback: &str) -> String {
    if primary.is_empty() {
        fallback.to_string()
    } else {
        primary.to_string()
    }
}

/// Called before each render to set gauges whose value is a snapshot of
/// state (gate timers, breaker cooldowns) rather than an event.
pub type Refresh = Arc<dyn Fn() + Send + Sync>;

/// `GET /metrics`, gated like `/internal`: 404 without a token, 401 unless
/// `Authorization: Bearer <token>` matches (constant time). Renders the
/// installed recorder; an empty body when none is installed.
pub fn router(token: String, refresh: Option<Refresh>) -> Router {
    let token: Arc<str> = Arc::from(token);
    Router::new().route(
        "/metrics",
        get(move |headers: HeaderMap| {
            let token = token.clone();
            let refresh = refresh.clone();
            async move { render(&token, refresh.as_deref(), &headers) }
        }),
    )
}

fn render(
    token: &str,
    refresh: Option<&(dyn Fn() + Send + Sync)>,
    headers: &HeaderMap,
) -> Response {
    if token.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if !presented.is_some_and(|p| token_matches(p, token)) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(refresh) = refresh {
        refresh();
    }
    let body = HANDLE
        .get()
        .map(PrometheusHandle::render)
        .unwrap_or_default();
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// Constant-time comparison: both sides are hashed first, so neither the
/// content nor the length of the token leaks through timing.
fn token_matches(presented: &str, expected: &str) -> bool {
    use sha2::Digest as _;
    let a = sha2::Sha256::digest(presented.as_bytes());
    let b = sha2::Sha256::digest(expected.as_bytes());
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

fn unix_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// The `reason` label of a failed login: the error kind, with the HTTP
/// status for an unexpected 4xx/5xx (a refused IP shows up as `http_403`).
pub fn login_failure_reason(error: &AppError) -> String {
    match error {
        AppError::InvalidHttpStatus(status @ 400..=599) => format!("http_{status}"),
        other => other.kind().to_string(),
    }
}

/// Fixed endpoint kind of a game API path, so the label set stays bounded
/// whatever ids the path carries.
pub fn endpoint_kind(path: &str) -> &'static str {
    let path = path.split_once('?').map_or(path, |(p, _)| p);
    if path.contains("suitemasterfile") || path.contains("master-data") {
        "master"
    } else if path.ends_with("/ranking-border") {
        "ranking_border"
    } else if path.ends_with("/ranking") {
        "ranking"
    } else if path.ends_with("/profile") {
        "profile"
    } else if path == "/system" {
        "system"
    } else if path == "/information" {
        "information"
    } else if path.contains("/housing-competition/") {
        "housing_competition"
    } else if path.contains("/custom-music-score/") {
        "custom_music_score"
    } else if path.contains("/mysekai/photo/") {
        "mysekai_photo"
    } else if path.ends_with("/login") {
        "login_metadata"
    } else {
        "other"
    }
}

// ---- game client ---------------------------------------------------------

pub fn login_attempt(region: ServerRegion) {
    counter!(names::LOGIN_ATTEMPTS, "region" => region.as_str()).increment(1);
}

pub fn login_result(region: ServerRegion, result: &Result<(), &AppError>) {
    match result {
        Ok(()) => counter!(names::LOGIN_SUCCESS, "region" => region.as_str()).increment(1),
        Err(error) => counter!(
            names::LOGIN_FAILURES,
            "region" => region.as_str(),
            "reason" => login_failure_reason(error)
        )
        .increment(1),
    }
}

pub fn login_gate_rejection(region: ServerRegion) {
    counter!(names::LOGIN_GATE_REJECTIONS, "region" => region.as_str()).increment(1);
}

/// A version-check login (producer, `/internal/login-probe`), which never
/// feeds the egress verdicts. `result`: `ok`, `failed`, `gated` (the login
/// gate was closed, so no login was attempted).
pub fn version_probe_login(region: ServerRegion, result: &'static str) {
    counter!(names::VERSION_PROBE_LOGINS, "region" => region.as_str(), "result" => result)
        .increment(1);
}

/// Why a session logged in again (or refreshed cookies) during a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloginTrigger {
    /// The game rejected the session token (403).
    Session,
    /// Upgrade required (426): versions refreshed, then a login.
    Upgrade,
    /// Cookies expired (403 with an XML body): cookie refresh.
    Cookies,
    /// A Provider credential was re-read after a rejected login.
    Provider,
    /// A session without a usable token logged in before its first call.
    FirstUse,
}

impl ReloginTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "403",
            Self::Upgrade => "426",
            Self::Cookies => "xml403",
            Self::Provider => "provider",
            Self::FirstUse => "first_use",
        }
    }
}

pub fn relogin(region: ServerRegion, trigger: ReloginTrigger) {
    counter!(names::RELOGINS, "region" => region.as_str(), "trigger" => trigger.as_str())
        .increment(1);
}

pub fn futile_recovery(region: ServerRegion, error: &AppError) {
    counter!(names::FUTILE_RECOVERIES, "region" => region.as_str(), "kind" => error.kind())
        .increment(1);
}

pub fn sessions(region: ServerRegion, count: usize) {
    gauge!(names::SESSIONS, "region" => region.as_str()).set(count as f64);
}

pub fn egress_state(region: ServerRegion, gated: bool, routes: &[String], active: usize) {
    gauge!(names::EGRESS_GATE_CLOSED, "region" => region.as_str()).set(f64::from(u8::from(gated)));
    for (index, route) in routes.iter().enumerate() {
        gauge!(names::EGRESS_ACTIVE_ROUTE, "region" => region.as_str(), "route" => route.clone())
            .set(f64::from(u8::from(index == active)));
    }
}

pub fn egress_gate_closed(region: ServerRegion, cause: &'static str) {
    counter!(names::EGRESS_GATE_CLOSURES, "region" => region.as_str(), "cause" => cause)
        .increment(1);
}

pub fn egress_switch(region: ServerRegion, route: &str) {
    counter!(names::EGRESS_SWITCHES, "region" => region.as_str(), "route" => route.to_string())
        .increment(1);
}

/// `kind`: `standby` (failover evaluation) or `failback` (primary check).
pub fn egress_probe(region: ServerRegion, route: &str, kind: &'static str, success: bool) {
    counter!(
        names::EGRESS_PROBES,
        "region" => region.as_str(),
        "route" => route.to_string(),
        "kind" => kind,
        "outcome" => if success { "success" } else { "failure" }
    )
    .increment(1);
}

/// Tracks one caller queued on an account's api lock: the waiter gauge
/// counts it until the guard is dropped (lock taken or call cancelled).
pub struct LockWait {
    region: ServerRegion,
    started: std::time::Instant,
    done: bool,
}

impl LockWait {
    pub fn start(region: ServerRegion) -> Self {
        gauge!(names::API_LOCK_WAITERS, "region" => region.as_str()).increment(1.0);
        Self {
            region,
            started: std::time::Instant::now(),
            done: false,
        }
    }

    /// The lock was taken: record the wait.
    pub fn acquired(mut self) {
        histogram!(names::API_LOCK_WAIT, "region" => self.region.as_str())
            .record(self.started.elapsed().as_secs_f64());
        self.finish();
    }

    fn finish(&mut self) {
        if !self.done {
            self.done = true;
            gauge!(names::API_LOCK_WAITERS, "region" => self.region.as_str()).decrement(1.0);
        }
    }
}

impl Drop for LockWait {
    fn drop(&mut self) {
        self.finish();
    }
}

pub fn game_api_call<T>(
    region: ServerRegion,
    path: &str,
    started: std::time::Instant,
    result: &Result<T, AppError>,
) {
    let endpoint = endpoint_kind(path);
    let outcome = match result {
        Ok(_) => "ok",
        Err(e) => e.kind(),
    };
    counter!(
        names::GAME_API_REQUESTS,
        "region" => region.as_str(),
        "endpoint" => endpoint,
        "outcome" => outcome
    )
    .increment(1);
    histogram!(names::GAME_API_DURATION, "region" => region.as_str(), "endpoint" => endpoint)
        .record(started.elapsed().as_secs_f64());
}

// ---- region router -------------------------------------------------------

/// Breaker states as gauge values.
pub const BREAKER_CLOSED: f64 = 0.0;
pub const BREAKER_OPEN: f64 = 1.0;
pub const BREAKER_HALF_OPEN: f64 = 2.0;

/// `kind`: `api` or `image`; `outcome`: `ok`, `target_fault`, `game_error`.
pub fn router_request(
    region: ServerRegion,
    target: &str,
    kind: &'static str,
    outcome: &'static str,
) {
    counter!(
        names::ROUTER_REQUESTS,
        "region" => region.as_str(),
        "target" => target.to_string(),
        "kind" => kind,
        "outcome" => outcome
    )
    .increment(1);
}

pub fn router_fallback(region: ServerRegion, target: &str) {
    counter!(names::ROUTER_FALLBACKS, "region" => region.as_str(), "target" => target.to_string())
        .increment(1);
}

pub fn router_breaker_state(region: ServerRegion, target: &str, state: f64) {
    gauge!(names::ROUTER_BREAKER_STATE, "region" => region.as_str(), "target" => target.to_string())
        .set(state);
}

pub fn router_breaker_opened(region: ServerRegion, target: &str) {
    counter!(names::ROUTER_BREAKER_OPENS, "region" => region.as_str(), "target" => target.to_string())
        .increment(1);
}

// ---- API response cache --------------------------------------------------

/// `result`: `hit`, `stale`, `miss`, `bypass` (`?cache=false`), `disabled`
/// (no window configured for the endpoint).
pub fn api_cache(region: ServerRegion, cache: &'static str, result: &'static str) {
    counter!(
        names::API_CACHE_REQUESTS,
        "region" => region.as_str(),
        "cache" => cache,
        "result" => result
    )
    .increment(1);
}

pub fn api_cache_coalesced(region: ServerRegion, cache: &'static str) {
    counter!(names::API_CACHE_COALESCED, "region" => region.as_str(), "cache" => cache)
        .increment(1);
}

// ---- master producer -----------------------------------------------------

/// Outcome of one master update check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterRunResult {
    /// New master data was written.
    Ok,
    NoChange,
    Failed,
    /// A new version was found but its production is held back after
    /// earlier failures (per-version backoff); nothing was downloaded.
    Backoff,
}

impl MasterRunResult {
    const ALL: [Self; 4] = [Self::Ok, Self::NoChange, Self::Failed, Self::Backoff];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NoChange => "no_change",
            Self::Failed => "failed",
            Self::Backoff => "backoff",
        }
    }
}

pub fn master_run(region: ServerRegion, result: MasterRunResult, duration: Duration) {
    let r = region.as_str();
    counter!(names::MASTER_RUNS, "region" => r, "result" => result.as_str()).increment(1);
    gauge!(names::MASTER_LAST_RUN, "region" => r).set(unix_secs());
    for candidate in MasterRunResult::ALL {
        gauge!(names::MASTER_LAST_RESULT, "region" => r, "result" => candidate.as_str())
            .set(f64::from(u8::from(candidate == result)));
    }
    histogram!(names::MASTER_RUN_DURATION, "region" => r).record(duration.as_secs_f64());
}

static PUBLISHED_VERSIONS: LazyLock<Mutex<HashMap<ServerRegion, String>>> =
    LazyLock::new(Mutex::default);

/// Info-style gauge: the published data version carries 1, the version it
/// replaced (in this process) drops to 0.
pub fn master_data_version(region: ServerRegion, data_version: &str) {
    set_data_version(&PUBLISHED_VERSIONS, region, data_version);
}

fn set_data_version(
    published: &Mutex<HashMap<ServerRegion, String>>,
    region: ServerRegion,
    data_version: &str,
) {
    let previous = published.lock().insert(region, data_version.to_string());
    if let Some(previous) = previous.filter(|p| p != data_version) {
        gauge!(names::MASTER_DATA_VERSION, "region" => region.as_str(), "data_version" => previous)
            .set(0.0);
    }
    gauge!(
        names::MASTER_DATA_VERSION,
        "region" => region.as_str(),
        "data_version" => data_version.to_string()
    )
    .set(1.0);
}

pub fn master_download_bytes(region: ServerRegion, bytes: u64) {
    counter!(names::MASTER_DOWNLOAD_BYTES, "region" => region.as_str()).increment(bytes);
}

// ---- registry ------------------------------------------------------------

/// `outcome`: `published` (new `current`), `unchanged`, `failed`.
pub fn registry_publish(region: ServerRegion, outcome: &'static str) {
    counter!(names::REGISTRY_PUBLISHES, "region" => region.as_str(), "outcome" => outcome)
        .increment(1);
    if outcome == "published" {
        gauge!(names::REGISTRY_LAST_PUBLISH, "region" => region.as_str()).set(unix_secs());
    }
}

/// `op`: `file` (one blob) or `bundle` (a whole manifest's blobs).
pub fn registry_blob_read_error(op: &'static str) {
    counter!(names::REGISTRY_BLOB_READ_ERRORS, "op" => op).increment(1);
}

// ---- ingest --------------------------------------------------------------

pub fn ingest_run(target: &str, region: ServerRegion, result: &'static str) {
    counter!(
        names::INGEST_RUNS,
        "target" => target.to_string(),
        "region" => region.as_str(),
        "result" => result
    )
    .increment(1);
    gauge!(
        names::INGEST_LAST_RUN,
        "target" => target.to_string(),
        "region" => region.as_str()
    )
    .set(unix_secs());
}

pub fn ingest_rows_written(target: &str, region: ServerRegion, rows: u64) {
    counter!(
        names::INGEST_ROWS_WRITTEN,
        "target" => target.to_string(),
        "region" => region.as_str()
    )
    .increment(rows);
}

pub fn ingest_run_duration(region: ServerRegion, duration: Duration) {
    histogram!(names::INGEST_RUN_DURATION, "region" => region.as_str())
        .record(duration.as_secs_f64());
}

// ---- Nuverse restoration -------------------------------------------------

static WARNED: LazyLock<Mutex<std::collections::HashSet<String>>> = LazyLock::new(Mutex::default);

/// True the first time `key` is seen in this process (for warn-once logs).
fn first_time(key: String) -> bool {
    WARNED.lock().insert(key)
}

/// A Nuverse master table the schema bundle has no entry for: it passes
/// through unrestored (flat arrays instead of objects). Counted once per key
/// per process (it is seen for every row of a streamed table).
pub fn nuverse_unmapped_master_key(key: &str) {
    if first_time(format!("master:{key}")) {
        counter!(names::NUVERSE_UNMAPPED_MASTER_KEYS).increment(1);
        tracing::warn!(
            "Nuverse master table {key:?} has no schema in the bundle; it is kept unrestored"
        );
    }
}

/// A record array carried values at positions its schema has no field for
/// (the game added fields the bundle does not know): they are dropped.
pub fn nuverse_unmapped_positions(schema: Option<&str>, count: u64) {
    counter!(names::NUVERSE_UNMAPPED_POSITIONS).increment(count);
    let schema = schema.unwrap_or("<anonymous>");
    if first_time(format!("record:{schema}")) {
        tracing::warn!(
            "Nuverse record {schema:?} has more array positions than its schema; the extra values \
             are dropped (update the schema bundle)"
        );
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! Capture metrics emitted on the current thread (current-thread Tokio
    //! tests included) with an in-memory recorder that keeps every value.

    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use metrics::{
        Counter, Gauge, Histogram, HistogramFn, Key, KeyName, Metadata, Recorder, SharedString,
        Unit,
    };
    use parking_lot::Mutex;

    #[derive(Default)]
    struct Samples(Mutex<Vec<f64>>);

    impl HistogramFn for Samples {
        fn record(&self, value: f64) {
            self.0.lock().push(value);
        }
    }

    #[derive(Default)]
    pub struct TestRecorder {
        counters: Mutex<HashMap<Key, Arc<AtomicU64>>>,
        gauges: Mutex<HashMap<Key, Arc<AtomicU64>>>,
        histograms: Mutex<HashMap<Key, Arc<Samples>>>,
    }

    impl Recorder for TestRecorder {
        fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

        fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
            Counter::from_arc(self.counters.lock().entry(key.clone()).or_default().clone())
        }

        fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
            Gauge::from_arc(self.gauges.lock().entry(key.clone()).or_default().clone())
        }

        fn register_histogram(&self, key: &Key, _: &Metadata<'_>) -> Histogram {
            Histogram::from_arc(
                self.histograms
                    .lock()
                    .entry(key.clone())
                    .or_default()
                    .clone(),
            )
        }
    }

    fn matches(key: &Key, name: &str, labels: &[(&str, &str)]) -> bool {
        key.name() == name
            && labels.iter().all(|(k, v)| {
                key.labels()
                    .any(|label| label.key() == *k && label.value() == *v)
            })
    }

    pub struct Capture {
        recorder: &'static TestRecorder,
        _guard: metrics::LocalRecorderGuard<'static>,
    }

    /// Route this thread's metrics into a fresh recorder until the capture
    /// is dropped.
    pub fn capture() -> Capture {
        let recorder: &'static TestRecorder = Box::leak(Box::default());
        Capture {
            recorder,
            _guard: metrics::set_default_local_recorder(recorder),
        }
    }

    impl Capture {
        /// Sum of the counters named `name` whose labels include `labels`.
        pub fn counter(&self, name: &str, labels: &[(&str, &str)]) -> u64 {
            self.recorder
                .counters
                .lock()
                .iter()
                .filter(|(key, _)| matches(key, name, labels))
                .map(|(_, value)| value.load(Ordering::Relaxed))
                .sum()
        }

        /// The gauge named `name` whose labels include `labels`.
        pub fn gauge(&self, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
            self.recorder
                .gauges
                .lock()
                .iter()
                .find(|(key, _)| matches(key, name, labels))
                .map(|(_, value)| f64::from_bits(value.load(Ordering::Relaxed)))
        }

        /// Samples recorded into the histograms named `name` with `labels`.
        pub fn histogram_count(&self, name: &str, labels: &[(&str, &str)]) -> usize {
            self.recorder
                .histograms
                .lock()
                .iter()
                .filter(|(key, _)| matches(key, name, labels))
                .map(|(_, samples)| samples.0.lock().len())
                .sum()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn get(app: Router, auth: Option<&str>) -> (StatusCode, String, HeaderMap) {
        let mut req = Request::get("/metrics");
        if let Some(auth) = auth {
            req = req.header("authorization", auth);
        }
        let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap(), headers)
    }

    #[tokio::test]
    async fn metrics_endpoint_is_gated_like_internal() {
        // No token: the endpoint does not exist.
        let (status, _, _) = get(router(String::new(), None), Some("Bearer x")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let refreshed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook: Refresh = {
            let refreshed = refreshed.clone();
            Arc::new(move || {
                refreshed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        };
        let app = router("secret".to_string(), Some(hook));
        for auth in [
            None,
            Some("Bearer wrong"),
            Some("secret"),
            Some("Basic secret"),
        ] {
            let (status, _, _) = get(app.clone(), auth).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{auth:?}");
        }
        assert_eq!(refreshed.load(std::sync::atomic::Ordering::SeqCst), 0);

        let handle = install("test");
        counter!("haruki_sekai_test_metric_total").increment(1);
        handle.run_upkeep();
        let (status, body, headers) = get(app, Some("Bearer secret")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain; version=0.0.4"));
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(refreshed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(body.contains("haruki_sekai_build_info"), "{body}");
    }

    #[test]
    fn metrics_token_prefers_the_internal_token() {
        assert_eq!(metrics_token("internal", "admin"), "internal");
        assert_eq!(metrics_token("", "admin"), "admin");
        assert_eq!(metrics_token("", ""), "");
        assert!(token_matches("abc", "abc"));
        assert!(!token_matches("abc", "abd"));
        assert!(!token_matches("ab", "abc"));
    }

    #[test]
    fn labels_stay_bounded() {
        assert_eq!(endpoint_kind("/user/{userId}/123/profile"), "profile");
        assert_eq!(
            endpoint_kind("/user/{userId}/event/181/ranking?rankingViewType=top100"),
            "ranking"
        );
        assert_eq!(endpoint_kind("/event/181/ranking-border"), "ranking_border");
        assert_eq!(
            endpoint_kind("/user/{userId}/event/181/ranking-border"),
            "ranking_border"
        );
        assert_eq!(endpoint_kind("/system"), "system");
        assert_eq!(endpoint_kind("/information"), "information");
        assert_eq!(
            endpoint_kind("/user/{userId}/mysekai/housing-competition/3/list"),
            "housing_competition"
        );
        assert_eq!(
            endpoint_kind("/user/1/custom-music-score/published/search/x"),
            "custom_music_score"
        );
        assert_eq!(endpoint_kind("/user/1/mysekai/photo/2"), "mysekai_photo");
        assert_eq!(endpoint_kind("/api/suitemasterfile/1/2"), "master");
        assert_eq!(endpoint_kind("/user/77/login"), "login_metadata");
        assert_eq!(endpoint_kind("/anything/else"), "other");

        assert_eq!(
            login_failure_reason(&AppError::InvalidHttpStatus(403)),
            "http_403"
        );
        assert_eq!(
            login_failure_reason(&AppError::InvalidHttpStatus(200)),
            "invalid_http_status"
        );
        assert_eq!(
            login_failure_reason(&AppError::UpgradeRequired),
            "upgrade_required"
        );
    }

    #[test]
    fn lock_wait_balances_the_waiter_gauge_even_when_cancelled() {
        let capture = testing::capture();
        let wait = LockWait::start(ServerRegion::Jp);
        assert_eq!(
            capture.gauge(names::API_LOCK_WAITERS, &[("region", "jp")]),
            Some(1.0)
        );
        wait.acquired();
        drop(LockWait::start(ServerRegion::Jp));
        assert_eq!(
            capture.gauge(names::API_LOCK_WAITERS, &[("region", "jp")]),
            Some(0.0)
        );
        assert_eq!(
            capture.histogram_count(names::API_LOCK_WAIT, &[("region", "jp")]),
            1
        );
    }

    #[test]
    fn master_results_and_versions_are_exclusive() {
        let capture = testing::capture();
        master_run(
            ServerRegion::Kr,
            MasterRunResult::Failed,
            Duration::from_secs(1),
        );
        master_run(
            ServerRegion::Kr,
            MasterRunResult::Ok,
            Duration::from_secs(2),
        );
        let last = |result| {
            capture.gauge(
                names::MASTER_LAST_RESULT,
                &[("region", "kr"), ("result", result)],
            )
        };
        assert_eq!(last("ok"), Some(1.0));
        assert_eq!(last("failed"), Some(0.0));
        assert_eq!(last("no_change"), Some(0.0));
        assert_eq!(
            capture.counter(
                names::MASTER_RUNS,
                &[("region", "kr"), ("result", "failed")]
            ),
            1
        );
        // A private map: other tests publish versions concurrently.
        let published = Mutex::default();
        set_data_version(&published, ServerRegion::Kr, "1.0.0");
        set_data_version(&published, ServerRegion::Kr, "1.0.1");
        let version = |v| {
            capture.gauge(
                names::MASTER_DATA_VERSION,
                &[("region", "kr"), ("data_version", v)],
            )
        };
        assert_eq!(version("1.0.0"), Some(0.0));
        assert_eq!(version("1.0.1"), Some(1.0));
    }
}
