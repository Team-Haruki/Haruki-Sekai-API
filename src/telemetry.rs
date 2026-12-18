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
    pub const LOGIN_LOCK_WAIT: &str = "haruki_sekai_login_lock_wait_seconds";
    pub const LOGIN_LOCK_WAITERS: &str = "haruki_sekai_login_lock_waiters";
    pub const IMAGE_SLOT_WAIT: &str = "haruki_sekai_image_slot_wait_seconds";
    pub const IMAGE_SLOT_WAITERS: &str = "haruki_sekai_image_slot_waiters";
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

    pub const MASTER_SYNCS: &str = "haruki_sekai_master_syncs_total";
    pub const MASTER_SYNC_FAILURES: &str = "haruki_sekai_master_sync_failures_total";
    pub const MASTER_SYNC_DURATION: &str = "haruki_sekai_master_sync_duration_seconds";
    pub const MASTER_SYNC_BUNDLE_BYTES: &str = "haruki_sekai_master_sync_bundle_bytes_total";
    pub const MASTER_SYNC_LAST_SUCCESS: &str =
        "haruki_sekai_master_sync_last_success_timestamp_seconds";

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

    pub const AUTH_REQUESTS: &str = "haruki_sekai_auth_requests_total";

    pub const RELAY_TUNNELS: &str = "haruki_sekai_relay_tunnels_total";
    pub const RELAY_OPEN_TUNNELS: &str = "haruki_sekai_relay_open_tunnels";
    pub const RELAY_DIAL_DURATION: &str = "haruki_sekai_relay_dial_seconds";
    pub const RELAY_BYTES: &str = "haruki_sekai_relay_bytes_total";
}

/// Buckets of request-scale histograms (game calls, lock waits, relay dials).
const LATENCY_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];
/// Buckets of run-scale histograms (master production and sync, ingest).
const RUN_BUCKETS: &[f64] = &[0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0];

/// Install the process-wide Prometheus recorder (once; later calls return the
/// same handle) and start its upkeep task (`sekai_http::telemetry::install`).
/// Needs a Tokio runtime. `binary` labels `haruki_sekai_build_info`.
pub fn install(binary: &'static str) -> PrometheusHandle {
    let handle = sekai_http::telemetry::install(&[
        (names::GAME_API_DURATION, LATENCY_BUCKETS),
        (names::API_LOCK_WAIT, LATENCY_BUCKETS),
        (names::LOGIN_LOCK_WAIT, LATENCY_BUCKETS),
        (names::IMAGE_SLOT_WAIT, LATENCY_BUCKETS),
        (names::RELAY_DIAL_DURATION, LATENCY_BUCKETS),
        (names::MASTER_RUN_DURATION, RUN_BUCKETS),
        (names::MASTER_SYNC_DURATION, RUN_BUCKETS),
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

/// The tokens the egress relay's `GET /metrics` accepts: the `metrics`
/// capability token only. Never the legacy all-capability
/// `backend.internal_token` (a relay must not hold the admin token) and
/// never the relay token (it grants tunnels). Empty when unset: 404.
pub fn relay_metrics_tokens(backend: &crate::config::BackendConfig) -> Vec<String> {
    let token = backend.internal_tokens.metrics.trim();
    if token.is_empty() {
        Vec::new()
    } else {
        vec![token.to_string()]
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

/// What a login request sent to the game was for (the `purpose` label of
/// the login counters).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginPurpose {
    /// A login that serves calls: an account load, a relogin, a login
    /// before first use.
    Serving,
    /// A version-check login (the producer's check, `/internal/login-probe`).
    VersionCheck,
    /// An egress probe: a standby route during a failover evaluation, or the
    /// primary during a failback check.
    EgressProbe,
}

impl LoginPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Serving => "serving",
            Self::VersionCheck => "version_check",
            Self::EgressProbe => "egress_probe",
        }
    }
}

pub fn login_attempt(region: ServerRegion, purpose: LoginPurpose) {
    counter!(
        names::LOGIN_ATTEMPTS,
        "region" => region.as_str(),
        "purpose" => purpose.as_str()
    )
    .increment(1);
}

pub fn login_result(region: ServerRegion, purpose: LoginPurpose, result: &Result<(), &AppError>) {
    match result {
        Ok(()) => counter!(
            names::LOGIN_SUCCESS,
            "region" => region.as_str(),
            "purpose" => purpose.as_str()
        )
        .increment(1),
        Err(error) => counter!(
            names::LOGIN_FAILURES,
            "region" => region.as_str(),
            "purpose" => purpose.as_str(),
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
    /// A session without a usable token logged in before its first call
    /// (a standby's account, a Provider account, a failed load).
    FirstUse,
    /// A session logged in again because the region switched egress routes
    /// (its token belongs to the route it left).
    EgressSwitch,
}

impl ReloginTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "403",
            Self::Upgrade => "426",
            Self::Cookies => "xml403",
            Self::Provider => "provider",
            Self::FirstUse => "first_use",
            Self::EgressSwitch => "egress_switch",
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

/// One of an account's locks a caller can queue on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountLock {
    /// The api lock: every game call, login and token rotation.
    Api,
    /// The login lock: relogins and egress probes, taken before the api lock.
    Login,
    /// The image slot a CP image fetch holds while it waits for the api lock.
    Image,
}

impl AccountLock {
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Api => (names::API_LOCK_WAIT, names::API_LOCK_WAITERS),
            Self::Login => (names::LOGIN_LOCK_WAIT, names::LOGIN_LOCK_WAITERS),
            Self::Image => (names::IMAGE_SLOT_WAIT, names::IMAGE_SLOT_WAITERS),
        }
    }
}

/// Why a caller takes an account lock (the `purpose` label of the lock
/// metrics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockPurpose {
    /// A game API call.
    Call,
    /// A CP image fetch.
    Image,
    /// A login before a session's first use (or after an egress switch).
    FirstUse,
    /// A recovery: a relogin after 403/426, the versions read after it.
    Recovery,
    /// An account load's login.
    Load,
    /// A version-check login.
    VersionCheck,
    /// Standby probes after a route failure.
    Failover,
    /// The periodic check of the primary route.
    Failback,
    /// A Provider credential swap.
    Credential,
}

impl LockPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Image => "image",
            Self::FirstUse => "first_use",
            Self::Recovery => "recovery",
            Self::Load => "load",
            Self::VersionCheck => "version_check",
            Self::Failover => "failover",
            Self::Failback => "failback",
            Self::Credential => "credential",
        }
    }
}

/// Tracks one caller queued on an account lock: the waiter gauge counts it
/// until the guard is dropped (lock taken or call cancelled).
pub struct LockWait {
    region: ServerRegion,
    lock: AccountLock,
    purpose: LockPurpose,
    started: std::time::Instant,
    done: bool,
}

impl LockWait {
    pub fn start(region: ServerRegion, lock: AccountLock, purpose: LockPurpose) -> Self {
        let (_, waiters) = lock.names();
        gauge!(waiters, "region" => region.as_str(), "purpose" => purpose.as_str()).increment(1.0);
        Self {
            region,
            lock,
            purpose,
            started: std::time::Instant::now(),
            done: false,
        }
    }

    /// The lock was taken: record the wait.
    pub fn acquired(mut self) {
        let (wait, _) = self.lock.names();
        histogram!(wait, "region" => self.region.as_str(), "purpose" => self.purpose.as_str())
            .record(self.started.elapsed().as_secs_f64());
        self.finish();
    }

    fn finish(&mut self) {
        if !self.done {
            self.done = true;
            let (_, waiters) = self.lock.names();
            gauge!(
                waiters,
                "region" => self.region.as_str(),
                "purpose" => self.purpose.as_str()
            )
            .decrement(1.0);
        }
    }
}

impl Drop for LockWait {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Await `acquire` (taking one of an account's locks), recording the wait.
pub async fn timed_lock<F: std::future::Future>(
    region: ServerRegion,
    lock: AccountLock,
    purpose: LockPurpose,
    acquire: F,
) -> F::Output {
    let wait = LockWait::start(region, lock, purpose);
    let guard = acquire.await;
    wait.acquired();
    guard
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

/// Info-style gauge: the region's data version (the version file's) carries
/// 1; the version it replaced (in this process) drops to 0, and an `_info`
/// series at 0 is left out of `/metrics` (`sekai_http::telemetry`), so the
/// old series disappears. Set from the version file at every check and sync,
/// so it is there right after a restart, and on every publish.
pub fn master_data_version(region: ServerRegion, data_version: &str) {
    set_data_version(&PUBLISHED_VERSIONS, region, data_version);
}

fn set_data_version(
    published: &Mutex<HashMap<ServerRegion, String>>,
    region: ServerRegion,
    data_version: &str,
) {
    if data_version.trim().is_empty() {
        return;
    }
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

// ---- master sync ---------------------------------------------------------

/// Outcome of one `MasterSyncer::sync_once`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterSyncResult {
    /// A bundle was pulled and applied.
    Synced,
    /// The owner had nothing new (the export backfill and git may still run).
    UpToDate,
    /// Another sync of the region was running; this trigger was folded into it.
    Skipped,
    Failed,
}

impl MasterSyncResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::UpToDate => "up_to_date",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

/// One sync from the region's owner. `failed_step` (with
/// [`MasterSyncResult::Failed`]): `owner_version`, `identity`, `bundle`,
/// `publish`.
pub fn master_sync(
    region: ServerRegion,
    result: MasterSyncResult,
    failed_step: Option<&'static str>,
    duration: Duration,
) {
    let r = region.as_str();
    counter!(names::MASTER_SYNCS, "region" => r, "result" => result.as_str()).increment(1);
    if result == MasterSyncResult::Skipped {
        return;
    }
    histogram!(names::MASTER_SYNC_DURATION, "region" => r).record(duration.as_secs_f64());
    match failed_step {
        Some(step) => {
            counter!(names::MASTER_SYNC_FAILURES, "region" => r, "step" => step).increment(1)
        }
        None => gauge!(names::MASTER_SYNC_LAST_SUCCESS, "region" => r).set(unix_secs()),
    }
}

pub fn master_sync_bundle_bytes(region: ServerRegion, bytes: u64) {
    counter!(names::MASTER_SYNC_BUNDLE_BYTES, "region" => region.as_str()).increment(bytes);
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

/// `kind`: `master` (a publish of the master directory) or `app_identity`
/// (`current` re-recorded with a new app identity, the files unchanged);
/// `outcome`: `published` (new `current`), `unchanged`, `failed`.
pub fn registry_publish(region: ServerRegion, kind: &'static str, outcome: &'static str) {
    counter!(
        names::REGISTRY_PUBLISHES,
        "region" => region.as_str(),
        "kind" => kind,
        "outcome" => outcome
    )
    .increment(1);
    if outcome == "published" {
        registry_last_publish(region, unix_secs());
    }
}

/// The unix time `current` last changed: set by every publish, and at
/// startup from the recorded `current` (its `generatedAt`).
pub fn registry_last_publish(region: ServerRegion, at_secs: f64) {
    gauge!(names::REGISTRY_LAST_PUBLISH, "region" => region.as_str()).set(at_secs);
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

/// Master tables and record schemas already warned about (warn-once logs).
/// Two sets so a lookup needs no key built per row.
static WARNED_MASTER_KEYS: LazyLock<Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(Mutex::default);
static WARNED_RECORDS: LazyLock<Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(Mutex::default);

/// True the first time `key` is seen in `warned` (for warn-once logs). Only
/// a first sighting allocates: every later call (every further row of a
/// streamed table) is a lookup by `&str`.
fn first_time(warned: &Mutex<std::collections::HashSet<String>>, key: &str) -> bool {
    let mut warned = warned.lock();
    if warned.contains(key) {
        return false;
    }
    warned.insert(key.to_owned())
}

/// A Nuverse master table the schema bundle has no entry for whose rows are
/// positional (arrays): they pass through unrestored, without field names.
/// Tables whose rows arrive as objects are not reported (they lose nothing).
/// Counted once per key per process (it is seen for every row of a streamed
/// table).
pub fn nuverse_unmapped_master_key(key: &str) {
    if first_time(&WARNED_MASTER_KEYS, key) {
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
    if first_time(&WARNED_RECORDS, schema) {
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

// ---- auth ----------------------------------------------------------------

/// The `reason` label of a refused request: a fixed name per refusal the
/// authenticators make (`auth`, `auth::simple_jwt`, `auth::hydra`), else
/// the status class. Never the message itself (it can carry decoder text).
pub fn auth_failure_reason(status: u16, message: &str) -> &'static str {
    match message {
        "Missing token" => "missing_token",
        "Invalid token header" => "invalid_header",
        "Unsupported authorization scheme" => "unsupported_scheme",
        "Invalid token payload" => "invalid_payload",
        "User not found" => "unknown_user",
        "Invalid credential" => "invalid_credential",
        "Not authorized for this server" => "server_not_granted",
        "Client not allowed" => "client_not_allowed",
        "Insufficient scope" => "insufficient_scope",
        "Token signing keys unavailable" => "keys_unavailable",
        "Token introspection unavailable" => "introspection_unavailable",
        "Invalid token: token is not active" => "inactive_token",
        "Database error" => "database_error",
        m if m.starts_with("Invalid token:") && m.contains("ExpiredSignature") => "expired",
        m if m.starts_with("Invalid token:") => "invalid_token",
        _ => match status {
            401 => "unauthorized",
            403 => "forbidden",
            500..=599 => "server_error",
            _ => "other",
        },
    }
}

/// One authenticated request's verdict. `method`: `simple_jwt`, `hydra`,
/// or `none` (no header of an enabled scheme); `rejection`: `None` when
/// accepted, else the status and message of the refusal.
pub fn auth_request(method: &'static str, rejection: Option<(u16, &str)>) {
    match rejection {
        None => counter!(
            names::AUTH_REQUESTS,
            "method" => method,
            "result" => "accepted",
            "reason" => "ok"
        )
        .increment(1),
        Some((status, message)) => counter!(
            names::AUTH_REQUESTS,
            "method" => method,
            "result" => "rejected",
            "reason" => auth_failure_reason(status, message)
        )
        .increment(1),
    }
}

// ---- egress relay --------------------------------------------------------

/// One connection to the egress relay, by how it ended before or at the
/// tunnel: `established`, `closed` (closed before sending anything, e.g. a
/// port probe), `unauthorized` (407), `bad_request` (400, 405,
/// 408: not a CONNECT, a broken or late head), `forbidden` (target not
/// allowed), `unreachable` (502), `timeout` (504), `over_capacity` (refused
/// at the tunnel limit), `error` (the connection failed while reading the
/// head).
pub fn relay_tunnel(result: &'static str) {
    counter!(names::RELAY_TUNNELS, "result" => result).increment(1);
}

/// Tunnels currently open (copying bytes) on the relay.
pub fn relay_open_tunnels(delta: f64) {
    gauge!(names::RELAY_OPEN_TUNNELS).increment(delta);
}

/// How long dialling the target took (`result`: `ok`, `unreachable`,
/// `timeout`).
pub fn relay_dial(result: &'static str, duration: Duration) {
    histogram!(names::RELAY_DIAL_DURATION, "result" => result).record(duration.as_secs_f64());
}

/// Bytes a finished tunnel copied: `direction` `upstream` (account node to
/// game) or `downstream` (game to account node).
pub fn relay_bytes(direction: &'static str, bytes: u64) {
    counter!(names::RELAY_BYTES, "direction" => direction).increment(bytes);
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
        // The relay takes only the metrics capability token.
        assert!(relay_metrics_tokens(&backend("internal_token: legacy")).is_empty());
        assert_eq!(
            relay_metrics_tokens(&backend(
                "internal_token: legacy\ninternal_tokens: {metrics: scrape}"
            )),
            ["scrape"]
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
        let jp = ("region", "jp");
        let call = ("purpose", "call");
        let wait = LockWait::start(ServerRegion::Jp, AccountLock::Api, LockPurpose::Call);
        assert_eq!(
            capture.gauge(names::API_LOCK_WAITERS, &[jp, call]),
            Some(1.0)
        );
        wait.acquired();
        drop(LockWait::start(
            ServerRegion::Jp,
            AccountLock::Api,
            LockPurpose::Call,
        ));
        assert_eq!(
            capture.gauge(names::API_LOCK_WAITERS, &[jp, call]),
            Some(0.0)
        );
        assert_eq!(
            capture.histogram_count(names::API_LOCK_WAIT, &[jp, call]),
            1
        );
    }

    // Each lock has its own pair of metrics; every purpose has a label.
    #[tokio::test]
    async fn timed_lock_records_the_wait_of_each_lock() {
        let capture = testing::capture();
        let jp = ("region", "jp");
        let value = timed_lock(
            ServerRegion::Jp,
            AccountLock::Login,
            LockPurpose::Recovery,
            async { 7 },
        )
        .await;
        assert_eq!(value, 7);
        timed_lock(
            ServerRegion::Jp,
            AccountLock::Image,
            LockPurpose::Image,
            async {},
        )
        .await;
        assert_eq!(
            capture.histogram_count(names::LOGIN_LOCK_WAIT, &[jp, ("purpose", "recovery")]),
            1
        );
        assert_eq!(
            capture.gauge(names::LOGIN_LOCK_WAITERS, &[jp, ("purpose", "recovery")]),
            Some(0.0)
        );
        assert_eq!(
            capture.histogram_count(names::IMAGE_SLOT_WAIT, &[jp, ("purpose", "image")]),
            1
        );
        assert_eq!(capture.histogram_count(names::API_LOCK_WAIT, &[jp]), 0);
        let purposes = [
            LockPurpose::Call,
            LockPurpose::Image,
            LockPurpose::FirstUse,
            LockPurpose::Recovery,
            LockPurpose::Load,
            LockPurpose::VersionCheck,
            LockPurpose::Failover,
            LockPurpose::Failback,
            LockPurpose::Credential,
        ]
        .map(LockPurpose::as_str);
        let unique: std::collections::HashSet<_> = purposes.iter().collect();
        assert_eq!(unique.len(), purposes.len());
        assert_eq!(
            [
                LoginPurpose::Serving,
                LoginPurpose::VersionCheck,
                LoginPurpose::EgressProbe
            ]
            .map(LoginPurpose::as_str),
            ["serving", "version_check", "egress_probe"]
        );
        assert_eq!(ReloginTrigger::EgressSwitch.as_str(), "egress_switch");
    }

    // The data version series follows the version: an empty version is a
    // no-op, a new one retires the old series (0, left out of /metrics).
    #[test]
    fn data_version_follows_the_version() {
        let capture = testing::capture();
        let published = Mutex::default();
        set_data_version(&published, ServerRegion::Tw, "");
        assert_eq!(
            capture.gauge(names::MASTER_DATA_VERSION, &[("region", "tw")]),
            None
        );
        set_data_version(&published, ServerRegion::Tw, "2.0");
        set_data_version(&published, ServerRegion::Tw, "2.0");
        set_data_version(&published, ServerRegion::Tw, "2.1");
        let version = |v| {
            capture.gauge(
                names::MASTER_DATA_VERSION,
                &[("region", "tw"), ("data_version", v)],
            )
        };
        assert_eq!(version("2.0"), Some(0.0));
        assert_eq!(version("2.1"), Some(1.0));
    }

    #[test]
    fn registry_publishes_are_counted_by_kind_and_stamp_the_last_publish() {
        let capture = testing::capture();
        let jp = ("region", "jp");
        registry_publish(ServerRegion::Jp, "app_identity", "unchanged");
        assert_eq!(capture.gauge(names::REGISTRY_LAST_PUBLISH, &[jp]), None);
        registry_publish(ServerRegion::Jp, "app_identity", "published");
        assert_eq!(
            capture.counter(
                names::REGISTRY_PUBLISHES,
                &[jp, ("kind", "app_identity"), ("outcome", "published")]
            ),
            1
        );
        assert!(capture.gauge(names::REGISTRY_LAST_PUBLISH, &[jp]).unwrap() > 1.0e9);
        registry_last_publish(ServerRegion::Jp, 42.0);
        assert_eq!(
            capture.gauge(names::REGISTRY_LAST_PUBLISH, &[jp]),
            Some(42.0)
        );
    }

    #[test]
    fn master_syncs_count_results_steps_and_bytes() {
        let capture = testing::capture();
        let kr = ("region", "kr");
        master_sync(
            ServerRegion::Kr,
            MasterSyncResult::Skipped,
            None,
            Duration::ZERO,
        );
        assert_eq!(
            capture.histogram_count(names::MASTER_SYNC_DURATION, &[kr]),
            0
        );
        master_sync(
            ServerRegion::Kr,
            MasterSyncResult::Failed,
            Some("bundle"),
            Duration::from_secs(1),
        );
        assert_eq!(capture.gauge(names::MASTER_SYNC_LAST_SUCCESS, &[kr]), None);
        master_sync(
            ServerRegion::Kr,
            MasterSyncResult::UpToDate,
            None,
            Duration::from_secs(1),
        );
        master_sync_bundle_bytes(ServerRegion::Kr, 10);
        assert_eq!(
            capture.counter(names::MASTER_SYNCS, &[kr, ("result", "skipped")]),
            1
        );
        assert_eq!(
            capture.counter(names::MASTER_SYNC_FAILURES, &[kr, ("step", "bundle")]),
            1
        );
        assert_eq!(
            capture.histogram_count(names::MASTER_SYNC_DURATION, &[kr]),
            2
        );
        assert!(capture
            .gauge(names::MASTER_SYNC_LAST_SUCCESS, &[kr])
            .is_some());
        assert_eq!(capture.counter(names::MASTER_SYNC_BUNDLE_BYTES, &[kr]), 10);
        assert_eq!(MasterSyncResult::Synced.as_str(), "synced");
    }

    #[test]
    fn warn_once_sets_take_each_key_once() {
        let warned = Mutex::default();
        assert!(first_time(&warned, "a"));
        assert!(!first_time(&warned, "a"));
        assert!(first_time(&warned, "b"));
        assert_eq!(warned.lock().len(), 2);
    }

    // Every refusal the authenticators make has a fixed reason; anything
    // else falls back to its status class, never to the message.
    #[test]
    fn auth_reasons_are_bounded() {
        for (status, message, reason) in [
            (401, "Missing token", "missing_token"),
            (401, "Invalid token header", "invalid_header"),
            (
                401,
                "Unsupported authorization scheme",
                "unsupported_scheme",
            ),
            (401, "Invalid token payload", "invalid_payload"),
            (401, "User not found", "unknown_user"),
            (401, "Invalid credential", "invalid_credential"),
            (403, "Not authorized for this server", "server_not_granted"),
            (403, "Client not allowed", "client_not_allowed"),
            (403, "Insufficient scope", "insufficient_scope"),
            (503, "Token signing keys unavailable", "keys_unavailable"),
            (
                503,
                "Token introspection unavailable",
                "introspection_unavailable",
            ),
            (401, "Invalid token: token is not active", "inactive_token"),
            (
                401,
                "Invalid token: not a JWT nor an opaque token of the issuer",
                "invalid_token",
            ),
            (500, "Database error", "database_error"),
            (401, "Invalid token: ExpiredSignature", "expired"),
            (401, "Invalid token: InvalidSignature", "invalid_token"),
            (401, "something new", "unauthorized"),
            (403, "something new", "forbidden"),
            (502, "something new", "server_error"),
            (418, "something new", "other"),
        ] {
            assert_eq!(auth_failure_reason(status, message), reason, "{message}");
        }
        let capture = testing::capture();
        auth_request("hydra", None);
        auth_request("simple_jwt", Some((401, "Invalid token: x")));
        assert_eq!(
            capture.counter(
                names::AUTH_REQUESTS,
                &[
                    ("method", "hydra"),
                    ("result", "accepted"),
                    ("reason", "ok")
                ]
            ),
            1
        );
        assert_eq!(
            capture.counter(
                names::AUTH_REQUESTS,
                &[("method", "simple_jwt"), ("reason", "invalid_token")]
            ),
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
