//! Multi-upstream routing for game API calls.
//!
//! A [`RegionRouter`] fronts one region with an ordered list of targets: the
//! local [`SekaiClient`] and/or remote Haruki Sekai API nodes (reached over the
//! private network, e.g. a VPN). Requests try targets in priority order;
//! target-level failures (node down, its accounts broken) fail over to the
//! next target and feed a passive per-target circuit breaker, while game-level
//! outcomes (maintenance, 404s) are returned as-is since another node would
//! see the same thing.
//!
//! Remote targets are driven through the peer node's `POST /internal/sekai-api`
//! endpoint (see `api::internal`), which executes the call on that node's local
//! client only — never through its own router — so forwarding cannot loop.
//!
//! A peer whose login gate is closed says why (`sekai_internal::GATE_HEADER`).
//! `identity` (its egress failover saw the game refuse the same account
//! through other IPs too) is not a target fault: the next target logs in the
//! same accounts with the same identity, fails the same way, and its logins
//! displace the peer's sessions. Any other answer fails over as before, so a
//! standby still covers a peer whose own IP is refused, or that is down.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value as JsonValue;
use tracing::{info, warn};

use crate::client::egress::gate_verdict_applies;
use crate::client::SekaiClient;
use crate::config::{ServerRegion, UpstreamConfig};
use crate::error::AppError;
use crate::telemetry;
use sekai_internal::GateReason;

/// Consecutive target-fault failures before a target's breaker opens.
const BREAKER_FAILURE_THRESHOLD: u32 = 3;
/// How long an open breaker sidelines its target before it is probed again.
const BREAKER_OPEN_COOLDOWN_MS: u64 = 30_000;

// The `/internal` DTOs live in `sekai-internal` (the node protocol crate);
// re-exported at their old paths.
pub use sekai_internal::{
    AccountPushRequest, AppIdentityRequest, GameStreamRequest, ImageKind, InternalApiRequest,
    InternalApiResponse, InternalImageRequest, LoginProbeRequest, LoginProbeResponse,
};

/// Execute an image fetch on a local client. Shared by the local router target
/// and the internal endpoint so both combine parameters identically.
pub(crate) async fn execute_local_image(
    client: &SekaiClient,
    kind: ImageKind,
    param1: &str,
    param2: &str,
) -> Result<Vec<u8>, AppError> {
    let combined = format!("{}/{}", param1, param2);
    match kind {
        ImageKind::CpMysekai => client.get_cp_mysekai_image(&combined).await,
        ImageKind::CpProfileCardThumbnail => {
            client.get_cp_custom_profile_card_thumbnail(&combined).await
        }
        ImageKind::CpMusicScore => client.get_cp_custom_music_score(&combined).await,
        ImageKind::CpHousingThumbnail => {
            client
                .get_cp_mysekai_housing_competition_thumbnail(&combined)
                .await
        }
        ImageKind::NuverseHousingThumbnail => client.get_nuverse_housing_thumbnail(&combined).await,
        ImageKind::NuverseMysekai => client.get_nuverse_mysekai_image(param1, param2).await,
    }
}

/// Whether an error indicts the *target* (its node, path, or accounts) rather
/// than the game itself. Target faults fail over to the next target and count
/// toward the breaker; everything else is returned to the caller unchanged,
/// because another node would observe the same outcome (maintenance, 404,
/// caller mistakes).
fn is_target_fault(e: &AppError) -> bool {
    match e {
        AppError::SessionError
        | AppError::CookieExpired
        | AppError::UpgradeRequired
        | AppError::SignatureError
        | AppError::NoAccountError
        | AppError::NoClientAvailable
        | AppError::InvalidHttpStatus(_)
        | AppError::CryptoError(_)
        | AppError::UpstreamData(_)
        | AppError::NetworkError(_)
        | AppError::DatabaseError(_)
        | AppError::RedisError(_)
        | AppError::IoError(_)
        | AppError::Internal(_) => true,
        AppError::UnderMaintenance
        | AppError::InvalidServerRegion(_)
        | AppError::ParseError(_)
        | AppError::AuthError(_)
        | AppError::NotFound(_)
        | AppError::Forbidden(_)
        | AppError::Unknown { .. } => false,
    }
}

/// A target's failed call: the error, and the login gate verdict a remote
/// target sent with it (`sekai_internal::GATE_HEADER`).
#[derive(Debug)]
struct Failure {
    error: AppError,
    gate: Option<GateReason>,
}

impl From<AppError> for Failure {
    fn from(error: AppError) -> Self {
        Self { error, gate: None }
    }
}

impl Failure {
    /// The target's login gate is closed for a cause every target shares
    /// (`identity`) and the error is the login-class refusal that verdict
    /// speaks for (`egress::gate_verdict_applies`): the call is not handed
    /// on. Any other error fails over whatever the header says.
    fn shared_cause(&self) -> bool {
        self.gate == Some(GateReason::Identity) && gate_verdict_applies(&self.error)
    }

    /// Whether the next target may do better ([`is_target_fault`]), unless
    /// the target said its gate is closed for a shared cause.
    fn fails_over(&self) -> bool {
        is_target_fault(&self.error) && !self.shared_cause()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Passive circuit breaker: opens after `BREAKER_FAILURE_THRESHOLD` consecutive
/// target faults, sidelining the target for `BREAKER_OPEN_COOLDOWN_MS`. Expiry
/// is the half-open probe: the next request tries the target again, and one
/// more failure immediately re-arms the cooldown (the counter stays above the
/// threshold until a success resets it).
struct CircuitBreaker {
    consecutive_failures: AtomicU32,
    open_until_ms: AtomicU64,
}

impl CircuitBreaker {
    fn new() -> Self {
        Self {
            consecutive_failures: AtomicU32::new(0),
            open_until_ms: AtomicU64::new(0),
        }
    }

    fn is_open(&self) -> bool {
        now_ms() < self.open_until_ms.load(Ordering::Relaxed)
    }

    /// `closed`, `open` (sidelined), or `half_open` (cooldown over, the next
    /// request probes the target; one more failure re-opens it).
    fn state(&self) -> &'static str {
        if self.is_open() {
            "open"
        } else if self.consecutive_failures.load(Ordering::Relaxed) >= BREAKER_FAILURE_THRESHOLD {
            "half_open"
        } else {
            "closed"
        }
    }

    fn on_success(&self) {
        self.consecutive_failures.store(0, Ordering::Relaxed);
        self.open_until_ms.store(0, Ordering::Relaxed);
    }

    /// Returns true when this failure (re-)opened the breaker.
    fn on_failure(&self) -> bool {
        let failures = self.consecutive_failures.fetch_add(1, Ordering::Relaxed) + 1;
        if failures >= BREAKER_FAILURE_THRESHOLD {
            self.open_until_ms
                .store(now_ms() + BREAKER_OPEN_COOLDOWN_MS, Ordering::Relaxed);
            true
        } else {
            false
        }
    }
}

/// A remote Haruki Sekai API node serving one region.
struct RemoteUpstream {
    name: String,
    client: sekai_internal::InternalClient,
}

impl RemoteUpstream {
    /// The error a failed call surfaces as: the peer's own error (and gate
    /// verdict) for an error envelope, otherwise a network error naming the
    /// upstream (a target fault, so the router fails over).
    fn error(&self, e: sekai_internal::CallError) -> Failure {
        use sekai_internal::CallError;
        match e {
            CallError::Send(e) | CallError::Body(e) => {
                AppError::NetworkError(format!("upstream {}: {}", self.name, e)).into()
            }
            CallError::Status { status, body } => AppError::NetworkError(format!(
                "upstream {} returned {}: {}",
                self.name,
                status,
                body.unwrap_or_default()
            ))
            .into(),
            CallError::Decode(e) => {
                AppError::NetworkError(format!("upstream {}: invalid envelope: {}", self.name, e))
                    .into()
            }
            CallError::Remote(remote) => Failure {
                gate: remote.gate,
                error: remote.into(),
            },
        }
    }

    async fn call(&self, req: &InternalApiRequest) -> Result<(JsonValue, u16), Failure> {
        self.client.sekai_api(req).await.map_err(|e| self.error(e))
    }

    /// Fetch an image through the peer. Success is raw bytes with an image
    /// content type; an `application/json` body on 200 is an error envelope.
    async fn call_image(&self, req: &InternalImageRequest) -> Result<Vec<u8>, Failure> {
        self.client
            .sekai_image(req)
            .await
            .map_err(|e| self.error(e))
    }
}

enum TargetKind {
    Local(Arc<SekaiClient>),
    Remote(RemoteUpstream),
}

struct Target {
    name: String,
    /// Name in metrics and `/health`, unique within the router: `local`,
    /// else the configured name, or `upstream<n>` (1-based list position)
    /// for an unnamed upstream (whose `name` is its URL) or one whose name
    /// is taken ([`target_labels`]).
    label: String,
    priority: i32,
    kind: TargetKind,
    breaker: CircuitBreaker,
}

impl Target {
    async fn call(&self, req: &InternalApiRequest) -> Result<(JsonValue, u16), Failure> {
        match &self.kind {
            TargetKind::Local(client) => {
                let result = if req.method == "POST" {
                    let body = req.body.clone().unwrap_or(JsonValue::Null);
                    client
                        .post_game_api_body(&req.path, &body, req.params.as_ref())
                        .await
                } else {
                    client.get_game_api(&req.path, req.params.as_ref()).await
                };
                result.map_err(Failure::from)
            }
            TargetKind::Remote(remote) => remote.call(req).await,
        }
    }

    async fn call_image(&self, req: &InternalImageRequest) -> Result<Vec<u8>, Failure> {
        match &self.kind {
            TargetKind::Local(client) => {
                execute_local_image(client, req.kind, &req.param1, &req.param2)
                    .await
                    .map_err(Failure::from)
            }
            TargetKind::Remote(remote) => remote.call_image(req).await,
        }
    }
}

/// One router target as `/health` reports it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouterTargetStatus {
    pub name: String,
    pub priority: i32,
    /// `local` or `remote`.
    pub kind: &'static str,
    /// `closed`, `open` or `half_open`.
    pub breaker: &'static str,
    pub consecutive_failures: u32,
}

fn breaker_gauge(state: &str) -> f64 {
    match state {
        "open" => telemetry::BREAKER_OPEN,
        "half_open" => telemetry::BREAKER_HALF_OPEN,
        _ => telemetry::BREAKER_CLOSED,
    }
}

/// The label of the local target; never given to a remote one.
const LOCAL_LABEL: &str = "local";

/// The metrics and `/health` label of each upstream (in list order),
/// unique within the router and, when the router has a local target
/// (`has_local`), never `local`: the configured name when it is free, else `upstream<n>` (`n`: the 1-based list position), else
/// `upstream<n>_<k>` with the smallest free `k` from 2. Configured names are
/// claimed first (the first of a repeated name keeps it), so a generated
/// label never takes a name the config gives. An entry with an empty url
/// (skipped by the router) still gets one, so positions stay stable.
fn target_labels(upstreams: &[UpstreamConfig], has_local: bool) -> Vec<String> {
    let mut taken = std::collections::HashSet::new();
    if has_local {
        taken.insert(LOCAL_LABEL.to_string());
    }
    let mut labels: Vec<Option<String>> = upstreams
        .iter()
        .map(|up| (!up.name.is_empty() && taken.insert(up.name.clone())).then(|| up.name.clone()))
        .collect();
    for (position, label) in (1..).zip(labels.iter_mut()) {
        if label.is_some() {
            continue;
        }
        let base = format!("upstream{position}");
        let mut candidate = base.clone();
        let mut k = 2;
        while taken.contains(&candidate) {
            candidate = format!("{base}_{k}");
            k += 1;
        }
        taken.insert(candidate.clone());
        *label = Some(candidate);
    }
    labels.into_iter().flatten().collect()
}

/// Ordered set of targets serving one region's game API calls.
pub struct RegionRouter {
    region: ServerRegion,
    targets: Vec<Target>,
    /// Single-flight and short memory cache of the public image routes.
    image_cache: crate::image_cache::ImageCache,
}

impl RegionRouter {
    /// Build a router from the local client (if this node has one for the
    /// region) and the configured remote upstreams. `internal_http` is the
    /// shared node-to-node reqwest client. Returns None when there is nothing
    /// to route to.
    pub fn new(
        region: ServerRegion,
        local: Option<(Arc<SekaiClient>, i32)>,
        upstreams: &[UpstreamConfig],
        internal_http: reqwest::Client,
    ) -> Option<Self> {
        let mut targets = Vec::new();
        // Local goes first so a stable sort keeps it ahead of equal-priority remotes.
        if let Some((client, priority)) = local {
            targets.push(Target {
                name: LOCAL_LABEL.to_string(),
                label: LOCAL_LABEL.to_string(),
                priority,
                kind: TargetKind::Local(client),
                breaker: CircuitBreaker::new(),
            });
        }
        let labels = target_labels(upstreams, !targets.is_empty());
        for ((up, label), position) in upstreams.iter().zip(labels).zip(1..) {
            if up.url.is_empty() {
                warn!(
                    "{} Skipping upstream with empty url",
                    region.as_str().to_uppercase()
                );
                continue;
            }
            if !up.name.is_empty() && up.name != label {
                warn!(
                    "{} Upstream #{} is named {:?}, which another target already uses; \
                     it shows as {:?} in metrics and /health",
                    region.as_str().to_uppercase(),
                    position,
                    up.name,
                    label
                );
            }
            let name = if up.name.is_empty() {
                up.url.clone()
            } else {
                up.name.clone()
            };
            targets.push(Target {
                name: name.clone(),
                label,
                priority: up.priority,
                kind: TargetKind::Remote(RemoteUpstream {
                    name,
                    client: sekai_internal::InternalClient::new(
                        internal_http.clone(),
                        &up.url,
                        &up.token,
                    ),
                }),
                breaker: CircuitBreaker::new(),
            });
        }
        if targets.is_empty() {
            return None;
        }
        targets.sort_by_key(|t| t.priority);
        info!(
            "{} Region router: {}",
            region.as_str().to_uppercase(),
            targets
                .iter()
                .map(|t| format!("{}(p{})", t.name, t.priority))
                .collect::<Vec<_>>()
                .join(" -> ")
        );
        Some(Self {
            region,
            targets,
            image_cache: crate::image_cache::ImageCache::default(),
        })
    }

    pub async fn get_game_api(
        &self,
        path: &str,
        params: Option<&HashMap<String, String>>,
    ) -> Result<(JsonValue, u16), AppError> {
        let req = InternalApiRequest {
            server: self.region.as_str().to_string(),
            method: "GET".to_string(),
            path: path.to_string(),
            params: params.cloned(),
            body: None,
        };
        self.dispatch(&req).await
    }

    pub async fn post_game_api_body<T: Serialize>(
        &self,
        path: &str,
        body: &T,
        params: Option<&HashMap<String, String>>,
    ) -> Result<(JsonValue, u16), AppError> {
        let body = serde_json::to_value(body)
            .map_err(|e| AppError::ParseError(format!("body serialization: {}", e)))?;
        let req = InternalApiRequest {
            server: self.region.as_str().to_string(),
            method: "POST".to_string(),
            path: path.to_string(),
            params: params.cloned(),
            body: Some(body),
        };
        self.dispatch(&req).await
    }

    /// Fetch an image via the first healthy target, with the same failover and
    /// breaker semantics as game API calls.
    pub async fn get_image(
        &self,
        kind: ImageKind,
        param1: &str,
        param2: &str,
    ) -> Result<Vec<u8>, AppError> {
        let req = InternalImageRequest {
            server: self.region.as_str().to_string(),
            kind,
            param1: param1.to_string(),
            param2: param2.to_string(),
        };
        let mut last_err = AppError::NoClientAvailable;
        for target in self.candidates() {
            match target.call_image(&req).await {
                Ok(bytes) => {
                    self.note_success(target, "image");
                    return Ok(bytes);
                }
                Err(failure) if failure.fails_over() => {
                    self.note_target_fault(target, "image", &failure.error);
                    last_err = failure.error;
                }
                Err(failure) => return Err(self.note_final(target, "image", failure)),
            }
        }
        Err(last_err)
    }

    /// [`Self::get_image`] for the public (unauthenticated) image routes:
    /// concurrent requests for the same image share one fetch, and a fetched
    /// content-addressed image (the custom music score) is served from
    /// memory for a minute ([`crate::image_cache`]); thumbnails are only
    /// coalesced. Only successes are kept.
    pub async fn get_public_image(
        &self,
        kind: ImageKind,
        param1: &str,
        param2: &str,
    ) -> Result<bytes::Bytes, AppError> {
        use crate::image_cache::ImageCacheOutcome;
        let key = format!("{kind:?}/{param1}/{param2}");
        let (result, outcome) = self
            .image_cache
            .get_or_fetch(&key, kind.content_addressed(), || async {
                self.get_image(kind, param1, param2)
                    .await
                    .map(bytes::Bytes::from)
            })
            .await;
        match outcome {
            ImageCacheOutcome::Hit => telemetry::api_cache(self.region, "public_image", "hit"),
            ImageCacheOutcome::Miss => telemetry::api_cache(self.region, "public_image", "miss"),
            ImageCacheOutcome::Coalesced => {
                telemetry::api_cache(self.region, "public_image", "miss");
                telemetry::api_cache_coalesced(self.region, "public_image");
            }
        }
        result
    }

    /// Every target in priority order with its breaker state.
    pub fn status(&self) -> Vec<RouterTargetStatus> {
        self.targets
            .iter()
            .map(|target| RouterTargetStatus {
                name: target.label.clone(),
                priority: target.priority,
                kind: match target.kind {
                    TargetKind::Local(_) => "local",
                    TargetKind::Remote(_) => "remote",
                },
                breaker: target.breaker.state(),
                consecutive_failures: target.breaker.consecutive_failures.load(Ordering::Relaxed),
            })
            .collect()
    }

    /// End every breaker's cooldown now (the next request is the
    /// half-open probe), as if `BREAKER_OPEN_COOLDOWN_MS` had passed.
    #[cfg(test)]
    pub(crate) fn expire_breakers_for_test(&self) {
        for target in &self.targets {
            target.breaker.open_until_ms.store(0, Ordering::Relaxed);
        }
    }

    /// Refresh the breaker gauges (cooldowns expire without an event).
    pub fn publish_metrics(&self) {
        for target in &self.targets {
            self.publish_breaker(target);
        }
    }

    fn publish_breaker(&self, target: &Target) {
        telemetry::router_breaker_state(
            self.region,
            &target.label,
            breaker_gauge(target.breaker.state()),
        );
    }

    /// A call served by any target but the top-priority one (it failed over,
    /// or its breaker is open) counts as a fallback.
    fn note_success(&self, target: &Target, kind: &'static str) {
        target.breaker.on_success();
        telemetry::router_request(self.region, &target.label, kind, "ok");
        if !std::ptr::eq(target, &self.targets[0]) {
            telemetry::router_fallback(self.region, &target.label);
        }
        self.publish_breaker(target);
    }

    /// Targets in priority order, closed breakers first; targets with open
    /// breakers are appended as a last resort so a total outage still probes
    /// them instead of failing without an attempt.
    fn candidates(&self) -> impl Iterator<Item = &Target> {
        let closed = self.targets.iter().filter(|t| !t.breaker.is_open());
        let open = self.targets.iter().filter(|t| t.breaker.is_open());
        closed.chain(open)
    }

    fn note_target_fault(&self, target: &Target, kind: &'static str, e: &AppError) {
        let opened = target.breaker.on_failure();
        telemetry::router_request(self.region, &target.label, kind, "target_fault");
        if opened {
            telemetry::router_breaker_opened(self.region, &target.label);
        }
        self.publish_breaker(target);
        warn!(
            "{} Target '{}' failed ({}){}, trying next",
            self.region.as_str().to_uppercase(),
            target.name,
            e,
            if opened { ", breaker opened" } else { "" }
        );
    }

    /// A failure that ends the request at `target`: a game-level outcome
    /// (`game_error`), or a target fault the target said every target
    /// shares (`identity_gate`: its login gate is closed on an identity
    /// verdict). Neither touches the breaker.
    fn note_final(&self, target: &Target, kind: &'static str, failure: Failure) -> AppError {
        if failure.shared_cause() {
            telemetry::router_request(self.region, &target.label, kind, "identity_gate");
            info!(
                "{} Target '{}' failed ({}) with its login gate closed for a stale identity: \
                 not trying the next target, which would log in the same accounts and fail alike",
                self.region.as_str().to_uppercase(),
                target.name,
                failure.error
            );
        } else {
            telemetry::router_request(self.region, &target.label, kind, "game_error");
        }
        failure.error
    }

    /// Try targets in candidate order. Target faults fail over, game-level
    /// outcomes (and a target's identity gate) return immediately.
    async fn dispatch(&self, req: &InternalApiRequest) -> Result<(JsonValue, u16), AppError> {
        let mut last_err = AppError::NoClientAvailable;
        for target in self.candidates() {
            match target.call(req).await {
                Ok(result) => {
                    self.note_success(target, "api");
                    return Ok(result);
                }
                Err(failure) if failure.fails_over() => {
                    self.note_target_fault(target, "api", &failure.error);
                    last_err = failure.error;
                }
                Err(failure) => return Err(self.note_final(target, "api", failure)),
            }
        }
        Err(last_err)
    }
}

/// Build the reqwest client used for node-to-node internal calls. No proxy
/// (peers are reached over the internal network directly) and a generous
/// timeout: the executing node may itself spend tens of seconds in the game
/// API retry/relogin state machine.
pub fn build_internal_http_client() -> Result<reqwest::Client, AppError> {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(75))
        .tcp_keepalive(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| AppError::NetworkError(e.to_string()))
}

/// Internal client for bulk node-to-node transfers (master bundles, relayed
/// master splits): no overall timeout — bodies can be large over WAN — but a
/// stall detector via read timeout, so a dead peer still fails promptly.
pub fn build_bulk_internal_http_client() -> Result<reqwest::Client, AppError> {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(std::time::Duration::from_secs(5))
        .read_timeout(std::time::Duration::from_secs(120))
        .tcp_keepalive(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| AppError::NetworkError(e.to_string()))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::Response;
    use axum::Router;

    use super::*;

    #[derive(Clone)]
    struct MockReply {
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
    }

    async fn mock_handler(State(reply): State<MockReply>) -> Response<Body> {
        Response::builder()
            .status(reply.status)
            .header("content-type", reply.content_type)
            .body(Body::from(reply.body))
            .unwrap()
    }

    async fn spawn_mock(reply: MockReply) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().fallback(mock_handler).with_state(reply);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), task)
    }

    fn upstream(url: String) -> RemoteUpstream {
        RemoteUpstream {
            name: "mock".to_string(),
            client: sekai_internal::InternalClient::new(
                build_internal_http_client().unwrap(),
                &url,
                "secret",
            ),
        }
    }

    fn api_request() -> InternalApiRequest {
        InternalApiRequest {
            server: "jp".to_string(),
            method: "GET".to_string(),
            path: "/system".to_string(),
            params: Some(HashMap::from([("q".to_string(), "v".to_string())])),
            body: None,
        }
    }

    fn image_request() -> InternalImageRequest {
        InternalImageRequest {
            server: "jp".to_string(),
            kind: ImageKind::CpMysekai,
            param1: "a".to_string(),
            param2: "b".to_string(),
        }
    }

    #[test]
    fn breaker_opens_after_threshold_and_resets_on_success() {
        let b = CircuitBreaker::new();
        assert!(!b.is_open());
        assert!(!b.on_failure());
        assert!(!b.on_failure());
        assert!(!b.is_open(), "below threshold stays closed");
        assert!(b.on_failure(), "third failure opens");
        assert!(b.is_open());
        b.on_success();
        assert!(!b.is_open());
        assert!(!b.on_failure(), "counter reset by success");
    }

    #[test]
    fn breaker_reopens_immediately_once_over_threshold() {
        let b = CircuitBreaker::new();
        for _ in 0..3 {
            b.on_failure();
        }
        // Simulate cooldown expiry (half-open probe window).
        b.open_until_ms.store(0, Ordering::Relaxed);
        assert!(!b.is_open());
        assert!(b.on_failure(), "single failure past threshold re-opens");
        assert!(b.is_open());
    }

    #[test]
    fn target_fault_classification() {
        // Fail over: the target node / its accounts are at fault.
        for e in [
            AppError::SessionError,
            AppError::NoAccountError,
            AppError::NoClientAvailable,
            AppError::NetworkError("x".into()),
            AppError::Internal("x".into()),
        ] {
            assert!(is_target_fault(&e), "{e:?} should fail over");
        }
        // Terminal: every node would see the same outcome.
        for e in [
            AppError::UnderMaintenance,
            AppError::ParseError("x".into()),
            AppError::NotFound("x".into()),
            AppError::Unknown {
                status: 404,
                body: String::new(),
            },
        ] {
            assert!(!is_target_fault(&e), "{e:?} should be terminal");
        }
    }

    #[test]
    fn error_kind_round_trips_through_envelope() {
        for e in [
            AppError::SessionError,
            AppError::UnderMaintenance,
            AppError::NetworkError("boom".into()),
            AppError::Unknown {
                status: 404,
                body: "nf".into(),
            },
        ] {
            let status = match &e {
                AppError::Unknown { status, .. } => Some(*status),
                _ => None,
            };
            let rebuilt = AppError::from_kind(e.kind(), status, "boom".into());
            assert_eq!(rebuilt.kind(), e.kind());
            assert_eq!(is_target_fault(&rebuilt), is_target_fault(&e));
        }
    }

    #[test]
    fn envelope_preserves_key_order() {
        let data: JsonValue =
            serde_json::from_str(r#"{"zebra":1,"alpha":2,"mid":{"b":1,"a":2}}"#).unwrap();
        let env = InternalApiResponse {
            ok: true,
            status: Some(200),
            data: Some(data),
            kind: None,
            message: None,
        };
        let json = serde_json::to_string(&env).unwrap();
        let parsed: InternalApiResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(
            serde_json::to_string(&parsed.data).unwrap(),
            r#"{"zebra":1,"alpha":2,"mid":{"b":1,"a":2}}"#
        );
    }

    #[test]
    fn router_orders_targets_by_priority_with_local_first_on_ties() {
        let http = reqwest::Client::new();
        let ups = vec![
            UpstreamConfig {
                url: "http://a".into(),
                token: String::new(),
                priority: 10,
                name: "a".into(),
            },
            UpstreamConfig {
                url: "http://b".into(),
                token: String::new(),
                priority: -1,
                name: "b".into(),
            },
        ];
        let router = RegionRouter::new(ServerRegion::Cn, None, &ups, http).unwrap();
        let names: Vec<_> = router.targets.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["b", "a"]);
    }

    // Labels are unique and never `local` for a remote: configured names
    // first, then `upstream<n>` (or `upstream<n>_<k>`) for the unnamed and
    // the clashing ones; without a clash they are what they always were.
    #[test]
    fn target_labels_are_unique() {
        let up = |name: &str, url: &str| UpstreamConfig {
            url: url.into(),
            token: String::new(),
            priority: 0,
            name: name.into(),
        };
        let labels = |ups: &[UpstreamConfig]| target_labels(ups, true);
        assert_eq!(
            labels(&[up("a", "http://a"), up("", "http://b")]),
            ["a", "upstream2"]
        );
        assert_eq!(
            labels(&[
                up("", "http://a"),
                up("upstream1", "http://b"),
                up("local", "http://c"),
                up("upstream1", "http://d"),
                up("", ""),
                up("upstream3", "http://f"),
            ]),
            [
                "upstream1_2",
                "upstream1",
                "upstream3_2",
                "upstream4",
                "upstream5",
                "upstream3",
            ]
        );

        let http = reqwest::Client::new();
        let ups = [
            up("local", "http://a"),
            up("", "http://b"),
            up("upstream2", "http://c"),
        ];
        // Without a local target, an upstream may keep the name `local`.
        let router = RegionRouter::new(ServerRegion::Cn, None, &ups, http).unwrap();
        let status: Vec<_> = router.status().into_iter().map(|t| t.name).collect();
        assert_eq!(status, ["local", "upstream2_2", "upstream2"]);
        let names: Vec<_> = router.targets.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            ["local", "http://b", "upstream2"],
            "logs keep the config"
        );
    }

    /// One value of every `AppError` variant. The match below has no
    /// wildcard: a new variant does not compile until it is listed here, and
    /// then the wire table test fails until the table has its row.
    fn one_of_each_app_error() -> Vec<AppError> {
        let all = vec![
            AppError::SessionError,
            AppError::CookieExpired,
            AppError::UpgradeRequired,
            AppError::UnderMaintenance,
            AppError::SignatureError,
            AppError::NoAccountError,
            AppError::NoClientAvailable,
            AppError::InvalidServerRegion("d".to_string()),
            AppError::InvalidHttpStatus(418),
            AppError::CryptoError("d".to_string()),
            AppError::ParseError("d".to_string()),
            AppError::UpstreamData("d".to_string()),
            AppError::NetworkError("d".to_string()),
            AppError::DatabaseError("d".to_string()),
            AppError::RedisError("d".to_string()),
            AppError::IoError("d".to_string()),
            AppError::AuthError("d".to_string()),
            AppError::NotFound("d".to_string()),
            AppError::Forbidden("d".to_string()),
            AppError::Internal("d".to_string()),
            AppError::Unknown {
                status: 418,
                body: "d".to_string(),
            },
        ];
        let mut listed = 0;
        for error in &all {
            match error {
                AppError::SessionError
                | AppError::CookieExpired
                | AppError::UpgradeRequired
                | AppError::UnderMaintenance
                | AppError::SignatureError
                | AppError::NoAccountError
                | AppError::NoClientAvailable
                | AppError::InvalidServerRegion(_)
                | AppError::InvalidHttpStatus(_)
                | AppError::CryptoError(_)
                | AppError::ParseError(_)
                | AppError::UpstreamData(_)
                | AppError::NetworkError(_)
                | AppError::DatabaseError(_)
                | AppError::RedisError(_)
                | AppError::IoError(_)
                | AppError::AuthError(_)
                | AppError::NotFound(_)
                | AppError::Forbidden(_)
                | AppError::Internal(_)
                | AppError::Unknown { .. } => listed += 1,
            }
        }
        assert_eq!(listed, all.len());
        all
    }

    /// Every `AppError` kind as it crosses the wire (`src/testdata/wire/
    /// app_errors.json`): the kind string, the message a receiver rebuilds,
    /// the HTTP status it maps to and whether the caller fails over on it.
    /// A rolling update mixes node versions, so none of these may change.
    #[test]
    fn app_error_kinds_match_the_wire_table() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/testdata/wire/app_errors.json"
        );
        let table: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        // One row per AppError variant, and no two variants share a kind.
        let variants: Vec<&str> = one_of_each_app_error().iter().map(AppError::kind).collect();
        let kinds: std::collections::BTreeSet<&str> = variants.iter().copied().collect();
        assert_eq!(kinds.len(), variants.len(), "duplicate kind: {variants:?}");
        let rows: std::collections::BTreeSet<&str> = table
            .iter()
            .map(|row| row["kind"].as_str().unwrap())
            .collect();
        assert_eq!(rows.len(), table.len(), "duplicate row in the wire table");
        assert_eq!(
            rows, kinds,
            "the wire table and the AppError variants differ"
        );
        for row in &table {
            let kind = row["kind"].as_str().unwrap();
            let status = row["envelopeStatus"].as_u64().map(|s| s as u16);
            let error = AppError::from_kind(kind, status, "d".to_string());
            assert_eq!(error.kind(), kind);
            assert_eq!(
                error.to_string(),
                row["message"].as_str().unwrap(),
                "{kind}"
            );
            assert_eq!(
                u64::from(error.status_code().as_u16()),
                row["httpStatus"].as_u64().unwrap(),
                "{kind}"
            );
            assert_eq!(
                is_target_fault(&error),
                row["targetFault"].as_bool().unwrap(),
                "{kind}"
            );
            // What `error_envelope` puts on the wire survives the trip back.
            let rebuilt = AppError::from_kind(error.kind(), status, "d".to_string());
            assert_eq!(rebuilt.to_string(), error.to_string());
        }
        // A kind from a newer node degrades to Internal, which fails over.
        let unknown = AppError::from_kind("future_kind", None, "m".to_string());
        assert_eq!(unknown.kind(), "internal");
        assert!(is_target_fault(&unknown));
        assert_eq!(
            AppError::from_kind("", None, "m".to_string()).kind(),
            "internal",
            "an envelope without a kind"
        );
    }

    #[test]
    fn image_kinds_publish_expected_content_types() {
        assert_eq!(
            ImageKind::CpMusicScore.content_type(),
            "application/octet-stream"
        );
        for kind in [
            ImageKind::CpMysekai,
            ImageKind::CpProfileCardThumbnail,
            ImageKind::CpHousingThumbnail,
            ImageKind::NuverseMysekai,
        ] {
            assert_eq!(kind.content_type(), "image/png");
        }
        assert!(build_internal_http_client().is_ok());
        assert!(build_bulk_internal_http_client().is_ok());
        assert!(RegionRouter::new(ServerRegion::Jp, None, &[], reqwest::Client::new()).is_none());
        let empty = UpstreamConfig {
            url: String::new(),
            token: String::new(),
            priority: 1,
            name: String::new(),
        };
        assert!(
            RegionRouter::new(ServerRegion::Jp, None, &[empty], reqwest::Client::new()).is_none()
        );
    }

    #[tokio::test]
    async fn remote_upstream_decodes_success_and_error_envelopes() {
        let success = serde_json::to_vec(&InternalApiResponse {
            ok: true,
            status: Some(409),
            data: Some(serde_json::json!({"result": "ok"})),
            kind: None,
            message: None,
        })
        .unwrap();
        let (url, server) = spawn_mock(MockReply {
            status: 200,
            content_type: "application/json",
            body: success,
        })
        .await;
        let (value, status) = upstream(url)
            .call(&api_request())
            .await
            .map_err(|f| f.error)
            .unwrap();
        assert_eq!(status, 409);
        assert_eq!(value["result"], "ok");
        server.abort();

        let error = serde_json::to_vec(&InternalApiResponse {
            ok: false,
            status: Some(503),
            data: None,
            kind: Some("under_maintenance".to_string()),
            message: Some("maintenance".to_string()),
        })
        .unwrap();
        let (url, server) = spawn_mock(MockReply {
            status: 200,
            content_type: "application/json",
            body: error,
        })
        .await;
        assert!(matches!(
            upstream(url)
                .call(&api_request())
                .await
                .map_err(|f| f.error),
            Err(AppError::UnderMaintenance)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn remote_upstream_reports_transport_and_envelope_failures() {
        for (status, body) in [(502, b"down".to_vec()), (200, b"not-json".to_vec())] {
            let (url, server) = spawn_mock(MockReply {
                status,
                content_type: "application/json",
                body,
            })
            .await;
            assert!(matches!(
                upstream(url)
                    .call(&api_request())
                    .await
                    .map_err(|f| f.error),
                Err(AppError::NetworkError(_))
            ));
            server.abort();
        }
        assert!(matches!(
            upstream("http://127.0.0.1:1".to_string())
                .call(&api_request())
                .await
                .map_err(|f| f.error),
            Err(AppError::NetworkError(_))
        ));
        // The wording is what callers of the public API see in `message`.
        for (status, body, expected) in [
            (
                502,
                b"down".to_vec(),
                "Network error: upstream mock returned 502 Bad Gateway: down",
            ),
            (
                200,
                b"not-json".to_vec(),
                "Network error: upstream mock: invalid envelope: expected ident at line 1 column 2",
            ),
        ] {
            let (url, server) = spawn_mock(MockReply {
                status,
                content_type: "application/json",
                body,
            })
            .await;
            let error = upstream(url)
                .call(&api_request())
                .await
                .map_err(|f| f.error)
                .unwrap_err();
            assert_eq!(error.to_string(), expected);
            server.abort();
        }
    }

    #[tokio::test]
    async fn remote_image_supports_bytes_and_error_envelopes() {
        let (url, server) = spawn_mock(MockReply {
            status: 200,
            content_type: "image/png",
            body: vec![1, 2, 3],
        })
        .await;
        assert_eq!(
            upstream(url)
                .call_image(&image_request())
                .await
                .map_err(|f| f.error)
                .unwrap(),
            vec![1, 2, 3]
        );
        server.abort();

        let body = serde_json::to_vec(&InternalApiResponse {
            ok: false,
            status: None,
            data: None,
            kind: Some("network".to_string()),
            message: Some("failed".to_string()),
        })
        .unwrap();
        let (url, server) = spawn_mock(MockReply {
            status: 200,
            content_type: "application/json",
            body,
        })
        .await;
        assert!(matches!(
            upstream(url)
                .call_image(&image_request())
                .await
                .map_err(|f| f.error),
            Err(AppError::NetworkError(_))
        ));
        server.abort();

        for (status, body) in [(500, b"down".to_vec()), (200, b"bad-json".to_vec())] {
            let (url, server) = spawn_mock(MockReply {
                status,
                content_type: "application/json",
                body,
            })
            .await;
            assert!(matches!(
                upstream(url)
                    .call_image(&image_request())
                    .await
                    .map_err(|f| f.error),
                Err(AppError::NetworkError(_))
            ));
            server.abort();
        }
    }

    // Failover, the breaker and its states are visible in metrics and in
    // `status()` (what `/health` lists); an unnamed upstream is labelled by
    // position, never by its URL.
    #[tokio::test]
    async fn router_reports_fallbacks_and_breaker_state() {
        use crate::telemetry::{names, testing};
        let capture = testing::capture();
        let api_body = serde_json::to_vec(&InternalApiResponse {
            ok: true,
            status: None,
            data: Some(serde_json::json!({"remote": true})),
            kind: None,
            message: None,
        })
        .unwrap();
        let (api_url, api_server) = spawn_mock(MockReply {
            status: 200,
            content_type: "application/json",
            body: api_body,
        })
        .await;
        let configs = [
            UpstreamConfig {
                url: "http://127.0.0.1:1".to_string(),
                token: String::new(),
                priority: 0,
                name: "broken".to_string(),
            },
            UpstreamConfig {
                url: api_url.clone(),
                token: "token".to_string(),
                priority: 1,
                name: String::new(),
            },
        ];
        let router = RegionRouter::new(
            ServerRegion::Tw,
            None,
            &configs,
            build_internal_http_client().unwrap(),
        )
        .unwrap();
        for _ in 0..BREAKER_FAILURE_THRESHOLD {
            router.get_game_api("/system", None).await.unwrap();
        }
        let tw = ("region", "tw");
        assert_eq!(
            capture.counter(
                names::ROUTER_REQUESTS,
                &[tw, ("target", "broken"), ("outcome", "target_fault")]
            ),
            u64::from(BREAKER_FAILURE_THRESHOLD)
        );
        assert_eq!(
            capture.counter(names::ROUTER_FALLBACKS, &[tw, ("target", "upstream2")]),
            u64::from(BREAKER_FAILURE_THRESHOLD)
        );
        assert_eq!(
            capture.counter(names::ROUTER_BREAKER_OPENS, &[tw, ("target", "broken")]),
            1
        );
        assert_eq!(
            capture.gauge(names::ROUTER_BREAKER_STATE, &[tw, ("target", "broken")]),
            Some(crate::telemetry::BREAKER_OPEN)
        );

        // Open: the broken target is skipped; still a fallback.
        router.get_game_api("/system", None).await.unwrap();
        assert_eq!(
            capture.counter(
                names::ROUTER_REQUESTS,
                &[tw, ("target", "upstream2"), ("outcome", "ok")]
            ),
            u64::from(BREAKER_FAILURE_THRESHOLD) + 1
        );
        let status = router.status();
        assert_eq!(status[0].name, "broken");
        assert_eq!((status[0].breaker, status[0].kind), ("open", "remote"));
        assert_eq!(status[0].consecutive_failures, BREAKER_FAILURE_THRESHOLD);
        assert_eq!(
            (status[1].name.as_str(), status[1].breaker),
            ("upstream2", "closed")
        );
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json[0]["consecutiveFailures"], BREAKER_FAILURE_THRESHOLD);
        assert!(!json.to_string().contains(&api_url), "no URLs in /health");

        // Cooldown over: half-open until the next request decides.
        router.targets[0]
            .breaker
            .open_until_ms
            .store(0, Ordering::Relaxed);
        router.publish_metrics();
        assert_eq!(router.status()[0].breaker, "half_open");
        assert_eq!(
            capture.gauge(names::ROUTER_BREAKER_STATE, &[tw, ("target", "broken")]),
            Some(crate::telemetry::BREAKER_HALF_OPEN)
        );
        api_server.abort();
    }

    #[tokio::test]
    async fn router_dispatches_get_post_image_and_fails_over() {
        let api_body = serde_json::to_vec(&InternalApiResponse {
            ok: true,
            status: None,
            data: Some(serde_json::json!({"remote": true})),
            kind: None,
            message: None,
        })
        .unwrap();
        let (api_url, api_server) = spawn_mock(MockReply {
            status: 200,
            content_type: "application/json",
            body: api_body,
        })
        .await;
        let configs = [
            UpstreamConfig {
                url: "http://127.0.0.1:1".to_string(),
                token: String::new(),
                priority: 0,
                name: "broken".to_string(),
            },
            UpstreamConfig {
                url: format!("{api_url}/"),
                token: "token".to_string(),
                priority: 1,
                name: String::new(),
            },
        ];
        let router = RegionRouter::new(
            ServerRegion::Jp,
            None,
            &configs,
            build_internal_http_client().unwrap(),
        )
        .unwrap();
        let (value, status) = router.get_game_api("/system", None).await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(value["remote"], true);
        let (value, _) = router
            .post_game_api_body("/post", &serde_json::json!({"x": 1}), None)
            .await
            .unwrap();
        assert_eq!(value["remote"], true);
        api_server.abort();

        let (image_url, image_server) = spawn_mock(MockReply {
            status: 200,
            content_type: "image/png",
            body: vec![7, 8],
        })
        .await;
        let config = UpstreamConfig {
            url: image_url,
            token: String::new(),
            priority: 0,
            name: "image".to_string(),
        };
        let router = RegionRouter::new(
            ServerRegion::Jp,
            None,
            &[config],
            build_internal_http_client().unwrap(),
        )
        .unwrap();
        assert_eq!(
            router
                .get_image(ImageKind::CpMysekai, "a", "b")
                .await
                .unwrap(),
            vec![7, 8]
        );
        image_server.abort();
    }

    /// A peer that answers every relayed call with `kind`, and `gate` in
    /// `x-haruki-gate` when given; counts the calls.
    async fn gated_peer(
        kind: &'static str,
        gate: Option<&'static str>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().fallback(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                let envelope = InternalApiResponse::error(kind, None, "refused");
                let mut response = Response::builder()
                    .status(200)
                    .header("content-type", "application/json");
                if let Some(gate) = gate {
                    response = response.header(sekai_internal::GATE_HEADER, gate);
                }
                response
                    .body(Body::from(serde_json::to_vec(&envelope).unwrap()))
                    .unwrap()
            }
        });
        (crate::test_support::serve(app).await, hits)
    }

    // The peer's gate verdict decides whether its target fault is handed
    // on: `identity` (refused through other IPs too) ends the request at
    // the peer, untouched breaker included; `route`, no header or a value
    // this build does not know fail over exactly as before. The verdict
    // speaks only for a login-class error (403/426): any other target fault
    // (a network error on a still-valid session, `internal`, `no_account`,
    // `crypto`) fails over even with `identity`. A game-level error stays a
    // game error whatever the header says.
    #[tokio::test]
    async fn an_identity_gate_is_not_handed_to_the_next_target() {
        use crate::telemetry::{names, testing};
        let capture = testing::capture();
        let cases = [
            ("upgrade_required", Some("identity"), false),
            ("session_error", Some("identity"), false),
            ("upgrade_required", Some("route"), true),
            ("upgrade_required", None, true),
            ("upgrade_required", Some("unknown-verdict"), true),
            ("network", Some("identity"), true),
            ("internal", Some("identity"), true),
            ("no_account", Some("identity"), true),
            ("crypto", Some("identity"), true),
        ];
        for (kind, gate, fails_over) in cases {
            let (peer_url, peer_hits) = gated_peer(kind, gate).await;
            let (next_url, next_hits) =
                crate::test_support::fake_peer(serde_json::json!({"from": "next"})).await;
            let upstream = |url: &str, name: &str, priority| UpstreamConfig {
                url: url.to_string(),
                token: "t".to_string(),
                priority,
                name: name.to_string(),
            };
            let router = RegionRouter::new(
                ServerRegion::Cn,
                None,
                &[
                    upstream(&peer_url, "master", 0),
                    upstream(&next_url, "next", 1),
                ],
                build_internal_http_client().unwrap(),
            )
            .unwrap();
            let api = router.get_game_api("/system", None).await;
            let image = router.get_image(ImageKind::CpMysekai, "a", "b").await;
            assert_eq!(peer_hits.load(Ordering::SeqCst), 2, "{kind} {gate:?}");
            if fails_over {
                assert_eq!(api.unwrap().0["from"], "next", "{kind} {gate:?}");
                // (The stand-in answers images with an envelope: an error.)
                assert!(image.is_err());
                assert_eq!(next_hits.load(Ordering::SeqCst), 2, "{kind} {gate:?}");
                assert_eq!(router.status()[0].consecutive_failures, 2);
            } else {
                let error = api.unwrap_err();
                assert_eq!(error.kind(), kind, "the peer's own error class");
                assert_eq!(image.unwrap_err().kind(), kind);
                assert_eq!(next_hits.load(Ordering::SeqCst), 0, "{kind}: not handed on");
                assert_eq!(
                    router.status()[0].consecutive_failures,
                    0,
                    "the breaker does not count it"
                );
            }
        }
        let cn = ("region", "cn");
        assert_eq!(
            capture.counter(
                names::ROUTER_REQUESTS,
                &[cn, ("target", "master"), ("outcome", "identity_gate")]
            ),
            4
        );
        assert_eq!(
            capture.counter(
                names::ROUTER_REQUESTS,
                &[cn, ("target", "master"), ("outcome", "target_fault")]
            ),
            14
        );

        // Maintenance is a game outcome with or without a verdict.
        let (peer_url, _) = gated_peer("under_maintenance", Some("identity")).await;
        let (next_url, next_hits) =
            crate::test_support::fake_peer(serde_json::json!({"from": "next"})).await;
        let router = RegionRouter::new(
            ServerRegion::Cn,
            None,
            &[
                UpstreamConfig {
                    url: peer_url,
                    token: String::new(),
                    priority: 0,
                    name: "m".to_string(),
                },
                UpstreamConfig {
                    url: next_url,
                    token: String::new(),
                    priority: 1,
                    name: "n".to_string(),
                },
            ],
            build_internal_http_client().unwrap(),
        )
        .unwrap();
        assert!(matches!(
            router.get_game_api("/system", None).await,
            Err(AppError::UnderMaintenance)
        ));
        assert_eq!(next_hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            capture.counter(
                names::ROUTER_REQUESTS,
                &[cn, ("target", "m"), ("outcome", "game_error")]
            ),
            1
        );
    }
}
