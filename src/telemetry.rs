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
use std::sync::LazyLock;
use std::time::Duration;

use metrics::{counter, gauge, histogram};
use metrics_exporter_prometheus::PrometheusHandle;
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
    pub const LOGIN_THROTTLED: &str = "haruki_sekai_login_throttled_total";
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
    pub const GAME_HTTP_REQUESTS: &str = "haruki_sekai_game_http_requests_total";

    pub const ROUTER_REQUESTS: &str = "haruki_sekai_router_requests_total";
    pub const ROUTER_FALLBACKS: &str = "haruki_sekai_router_fallbacks_total";
    pub const ROUTER_BREAKER_STATE: &str = "haruki_sekai_router_breaker_state";
    pub const ROUTER_BREAKER_OPENS: &str = "haruki_sekai_router_breaker_opens_total";
    pub const INTERNAL_STANDBY_REFUSALS: &str = "haruki_sekai_internal_standby_refusals_total";

    pub const API_CACHE_REQUESTS: &str = "haruki_sekai_api_cache_requests_total";
    pub const API_CACHE_COALESCED: &str = "haruki_sekai_api_cache_coalesced_total";

    pub const MASTER_RUNS: &str = "haruki_sekai_master_runs_total";
    pub const MASTER_LAST_RUN: &str = "haruki_sekai_master_last_run_timestamp_seconds";
    pub const MASTER_LAST_RESULT: &str = "haruki_sekai_master_last_result";
    pub const MASTER_RUN_DURATION: &str = "haruki_sekai_master_run_duration_seconds";
    pub const MASTER_DATA_VERSION: &str = "haruki_sekai_master_data_version_info";
    pub const MASTER_DOWNLOAD_BYTES: &str = "haruki_sekai_master_download_bytes_total";
    pub const MASTER_FAILURES: &str = "haruki_sekai_master_failures_total";
    pub const MASTER_CONSECUTIVE_FAILURES: &str = "haruki_sekai_master_consecutive_failures";
    pub const MASTER_BACKOFF_UNTIL: &str = "haruki_sekai_master_backoff_until_timestamp_seconds";
    pub const ASSET_UPDATER_CALLS: &str = "haruki_sekai_asset_updater_calls_total";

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
    pub const NUVERSE_SCHEMA_BUNDLE: &str = "haruki_sekai_nuverse_schema_bundle_info";
    pub const NUVERSE_SCHEMA_STALE: &str = "haruki_sekai_nuverse_schema_stale";
    pub const NUVERSE_SCHEMA_RELOADS: &str = "haruki_sekai_nuverse_schema_reloads_total";
}

/// Buckets of request-scale histograms (game calls, lock waits).
const LATENCY_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];
/// Buckets of run-scale histograms (master production, ingest).
const RUN_BUCKETS: &[f64] = &[0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0];

/// Install the process-wide Prometheus recorder (once; later calls return the
/// same handle) and start its upkeep task (`sekai_http::telemetry::install`).
/// Needs a Tokio runtime. `binary` labels `haruki_sekai_build_info`.
pub fn install(binary: &'static str) -> PrometheusHandle {
    let handle = sekai_http::telemetry::install(&[
        (names::GAME_API_DURATION, LATENCY_BUCKETS),
        (names::API_LOCK_WAIT, LATENCY_BUCKETS),
        (names::MASTER_RUN_DURATION, RUN_BUCKETS),
        (names::INGEST_RUN_DURATION, RUN_BUCKETS),
    ]);
    gauge!(names::BUILD_INFO, "binary" => binary, "version" => env!("CARGO_PKG_VERSION")).set(1.0);
    handle
}

// The token-gated `GET /metrics` route and its token rule live in
// `sekai_http::telemetry`; re-exported for the three serving binaries.
pub use sekai_http::telemetry::{metrics_token, router, router_any, Refresh};

/// The tokens `GET /metrics` accepts on a registry or ingest process: the
/// `metrics` capability token and the legacy `backend.internal_token` when
/// either is set, else the role's own admin token (`fallback`). With only
/// `internal_token` configured this is exactly [`metrics_token`].
pub fn metrics_tokens(backend: &crate::config::BackendConfig, fallback: &str) -> Vec<String> {
    let auth = backend.internal_auth();
    let accepted = auth.accepted(sekai_internal::Capability::Metrics);
    if accepted.is_empty() {
        vec![fallback.to_string()]
    } else {
        accepted.into_iter().map(str::to_string).collect()
    }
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

/// A login the region's login budget refused (nothing was sent). `kind`:
/// `relogin` (a recovery or a login before first use; the only kind today,
/// version checks are not rationed).
pub fn login_throttled(region: ServerRegion, kind: &'static str) {
    counter!(names::LOGIN_THROTTLED, "region" => region.as_str(), "kind" => kind).increment(1);
}

/// A version-check login (producer, `/internal/login-probe`), which never
/// feeds the egress verdicts. `result`: `ok`, `failed`, `maintenance` (the
/// game answered that it is under maintenance), `gated` (the login gate was
/// closed, so no login was attempted). The login budget never refuses one.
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

/// The `result` label of a game HTTP exchange that got a response.
pub fn http_status_class(status: u16) -> &'static str {
    match status {
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    }
}

/// One HTTP exchange with the game API host (`client::transport`), every
/// attempt and probe included: what the game server sees from this node per
/// egress route. `exchange`: `api`, `image`, `login`, `metadata`; `result`: a
/// status class (`http_status_class`), `network_error` or `header_timeout`.
pub fn game_http_request(
    region: ServerRegion,
    route: &str,
    exchange: &'static str,
    result: &'static str,
) {
    counter!(
        names::GAME_HTTP_REQUESTS,
        "region" => region.as_str(),
        "route" => route.to_string(),
        "exchange" => exchange,
        "result" => result
    )
    .increment(1);
}

// ---- region router -------------------------------------------------------

/// Breaker states as gauge values.
pub const BREAKER_CLOSED: f64 = 0.0;
pub const BREAKER_OPEN: f64 = 1.0;
pub const BREAKER_HALF_OPEN: f64 = 2.0;

/// `kind`: `api` or `image`; `outcome`: `ok`, `target_fault`, `game_error`,
/// `identity_gate` (a target fault the target's login gate verdict says the
/// next target shares: not handed on).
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

/// A peer's `/internal` call this node refused because the region is a
/// standby here (`endpoint`: `sekai_api`, `sekai_image`, `login_probe`,
/// `game_stream`).
pub fn internal_standby_refusal(region: ServerRegion, endpoint: &'static str) {
    counter!(names::INTERNAL_STANDBY_REFUSALS, "region" => region.as_str(), "endpoint" => endpoint)
        .increment(1);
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
    /// The version-check login found the game under maintenance. Not a
    /// failure: no failure count, streak or backoff moves.
    Maintenance,
}

impl MasterRunResult {
    const ALL: [Self; 5] = [
        Self::Ok,
        Self::NoChange,
        Self::Failed,
        Self::Backoff,
        Self::Maintenance,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NoChange => "no_change",
            Self::Failed => "failed",
            Self::Backoff => "backoff",
            Self::Maintenance => "maintenance",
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

/// A failed update check and where it failed: `version_file`,
/// `version_check`, `download`, or a publish stage (`exports`, `prune`,
/// `version`).
pub fn master_failure(region: ServerRegion, step: &'static str) {
    counter!(names::MASTER_FAILURES, "region" => region.as_str(), "step" => step).increment(1);
}

/// The producer's failure streak and, while a failing version is held back,
/// when it is attempted again (`backoff_until_ms`, unix ms; 0 when none).
pub fn master_producer_state(
    region: ServerRegion,
    consecutive_failures: u32,
    backoff_until_ms: Option<u64>,
) {
    let r = region.as_str();
    gauge!(names::MASTER_CONSECUTIVE_FAILURES, "region" => r).set(f64::from(consecutive_failures));
    gauge!(names::MASTER_BACKOFF_UNTIL, "region" => r)
        .set(backoff_until_ms.map_or(0.0, |ms| ms as f64 / 1000.0));
}

/// One asset-updater notification outcome: `ok`, `error_status`,
/// `disabled` (409 "is disabled"), `busy_gave_up` (409 after every retry),
/// `network_error`, `already_running` (the same version's calls were still
/// running), `superseded` (a newer version stopped them).
pub fn asset_updater_call(region: ServerRegion, outcome: &'static str) {
    counter!(names::ASSET_UPDATER_CALLS, "region" => region.as_str(), "outcome" => outcome)
        .increment(1);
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

/// A Nuverse master table the schema bundle has no entry for whose rows are
/// positional (arrays): they pass through unrestored, without field names.
/// Tables whose rows arrive as objects are not reported (they lose nothing).
/// Counted once per key per process (it is seen for every row of a streamed
/// table).
pub fn nuverse_unmapped_master_key(key: &str) {
    if first_time(format!("master:{key}")) {
        counter!(names::NUVERSE_UNMAPPED_MASTER_KEYS).increment(1);
        tracing::warn!(
            "Nuverse master table {key:?} has positional rows and no schema in the bundle; they pass through without field names"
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

/// Info-style gauge: the `gameVersion` of the schema bundle a Nuverse region
/// restores with (`unknown` without a manifest) carries 1; `replaced`, the
/// one that schema restored with before a switch, drops to 0. The schema
/// names what it replaced: a process-wide "last published" per region would
/// zero a bundle another schema of the region (the master producer's) still
/// restores with, and lets unrelated schemas race on one shared value.
pub fn nuverse_schema_bundle(region: ServerRegion, game_version: &str, replaced: Option<&str>) {
    if let Some(replaced) = replaced.filter(|r| *r != game_version) {
        gauge!(
            names::NUVERSE_SCHEMA_BUNDLE,
            "region" => region.as_str(),
            "game_version" => replaced.to_string()
        )
        .set(0.0);
    }
    gauge!(
        names::NUVERSE_SCHEMA_BUNDLE,
        "region" => region.as_str(),
        "game_version" => game_version.to_string()
    )
    .set(1.0);
}

/// 1 while a Nuverse region's schema bundle is older (major.minor) than the
/// region's data version, 0 otherwise (also when either is unknown).
pub fn nuverse_schema_stale(region: ServerRegion, stale: bool) {
    gauge!(names::NUVERSE_SCHEMA_STALE, "region" => region.as_str())
        .set(f64::from(u8::from(stale)));
}

/// A schema bundle reselection after the region's version moved to another
/// major.minor: `switched` (another bundle loaded), `kept` (the loaded one is
/// still the best), `failed` (the loaded one stays; retried later).
pub fn nuverse_schema_reload(region: ServerRegion, result: &'static str) {
    counter!(names::NUVERSE_SCHEMA_RELOADS, "region" => region.as_str(), "result" => result)
        .increment(1);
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
    use axum::http::{HeaderMap, Request, StatusCode};
    use axum::Router;
    use sekai_http::telemetry::token_matches;
    use std::sync::Arc;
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

    // A registry or ingest started with the API's config file: the metrics
    // capability token and the legacy token both work; with neither set the
    // role's own admin token does (the old `metrics_token` rule).
    #[test]
    fn metrics_tokens_follow_the_capability_then_the_role_token() {
        let backend =
            |yaml: &str| -> crate::config::BackendConfig { serde_yaml::from_str(yaml).unwrap() };
        assert_eq!(metrics_tokens(&backend("{}"), "admin"), ["admin"]);
        assert_eq!(
            metrics_tokens(&backend("internal_token: legacy"), "admin"),
            ["legacy"]
        );
        assert_eq!(
            metrics_tokens(
                &backend("internal_token: legacy\ninternal_tokens: {metrics: scrape}"),
                "admin"
            ),
            ["scrape", "legacy"]
        );
        assert_eq!(
            metrics_tokens(
                &backend("internal_tokens: {metrics: scrape, game_relay: relay}"),
                "admin"
            ),
            ["scrape"]
        );
        // Another capability's token alone does not open /metrics.
        assert_eq!(
            metrics_tokens(&backend("internal_tokens: {game_relay: relay}"), "admin"),
            ["admin"]
        );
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

        for (status, class) in [
            (200, "2xx"),
            (302, "3xx"),
            (403, "4xx"),
            (426, "4xx"),
            (503, "5xx"),
            (100, "other"),
            (999, "other"),
        ] {
            assert_eq!(http_status_class(status), class, "{status}");
        }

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
