use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use axum::{
    extract::{MatchedPath, State},
    middleware,
    routing::{get, post, put, MethodRouter},
    Json, Router,
};
use serde::Serialize;
use tower_http::compression::predicate::{NotForContentType, Predicate};
use tower_http::compression::{CompressionLayer, DefaultPredicate};
use tower_http::trace::TraceLayer;

use crate::AppState as MainAppState;
use sekai_internal::{paths, Capability};

use super::apis;
use super::image;
use super::internal;
use super::middleware::auth_middleware;

static START_TIME: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Whether a local region can serve game calls right now.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegionHealth {
    pub sessions: usize,
    /// Active egress route and whether it is the primary one.
    pub egress: String,
    pub primary: bool,
    /// Logins are being refused locally (see `client::egress`).
    pub gated: bool,
    /// Unix ms of the last successful game call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    /// `degraded` when a local region has no sessions or its login gate is
    /// closed; the process being up is not the same as regions serving.
    pub status: &'static str,
    pub version: &'static str,
    pub uptime_secs: u64,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub regions: BTreeMap<&'static str, RegionHealth>,
    /// Each region router's targets in priority order with their circuit
    /// breaker state. Informational: it does not change `status`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub routers: BTreeMap<&'static str, Vec<crate::upstream::RouterTargetStatus>>,
    /// Optional dependencies that were down at startup and have not
    /// answered yet (`redis`, `masterDatabase`: `"connecting"`). Listed only
    /// while one is pending, which also makes `status` `degraded`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub dependencies: BTreeMap<&'static str, &'static str>,
    /// Each master producer on this node (`updater::ProducerSnapshot`): the
    /// last check, its result and error step, the failure streak and the
    /// backoff of a failing version. Informational: it does not change
    /// `status`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub producers: BTreeMap<&'static str, crate::updater::ProducerSnapshot>,
    /// Public API auth (`crate::auth::Auth::health`): `{"mode":"open"}` when
    /// no scheme is on, the Hydra signing keys when Hydra is on; absent on a
    /// simple-JWT-only node. Informational: it does not change `status`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<crate::auth::AuthHealth>,
}

pub async fn health_check(State(state): State<Arc<MainAppState>>) -> Json<HealthResponse> {
    let start = START_TIME.get_or_init(Instant::now);
    let uptime = start.elapsed().as_secs();
    let mut regions: BTreeMap<&'static str, RegionHealth> = state
        .clients
        .iter()
        .map(|(region, client)| {
            let egress = client.egress_status();
            (
                region.as_str(),
                RegionHealth {
                    sessions: client.session_count(),
                    egress: egress.active,
                    primary: egress.primary,
                    gated: egress.gated,
                    last_success_at: egress.last_success_at,
                },
            )
        })
        .collect();
    // A region that is enabled but whose client failed to initialise is not
    // in `clients` at all. It cannot serve, so it must not vanish from here.
    for (region, server) in &state.config.servers {
        if server.enabled && !state.clients.contains_key(region) {
            regions.insert(
                region.as_str(),
                RegionHealth {
                    sessions: 0,
                    egress: String::new(),
                    primary: false,
                    gated: false,
                    last_success_at: None,
                },
            );
        }
    }
    let mut dependencies = BTreeMap::new();
    if state.redis.is_pending() {
        dependencies.insert("redis", "connecting");
    }
    if state.master_db_pending.is_pending() {
        dependencies.insert("masterDatabase", "connecting");
    }
    let serving = dependencies.is_empty()
        && regions
            .values()
            .all(|region| region.sessions > 0 && !region.gated);
    let routers = state
        .routers
        .iter()
        .map(|(region, router)| (region.as_str(), router.status()))
        .collect();
    Json(HealthResponse {
        status: if serving { "ok" } else { "degraded" },
        version: env!("CARGO_PKG_VERSION"),
        uptime_secs: uptime,
        regions,
        routers,
        dependencies,
        producers: state.producers.snapshot(),
        auth: state.auth.health(),
    })
}

/// Snapshot gauges for `/metrics`: sessions, egress gate and route, router
/// breakers. Their values depend on timers, not only on events.
pub fn refresh_metrics(state: &MainAppState) {
    for (region, client) in &state.clients {
        crate::telemetry::sessions(*region, client.session_count());
        client.publish_egress_metrics();
    }
    for router in state.routers.values() {
        router.publish_metrics();
    }
}

/// The default predicate plus a content-type exclusion for octet streams:
/// those bodies are AES ciphertext (the `/internal/game-stream` relay of a
/// whole master split, custom music scores), so compressing them only burns
/// CPU on the account node for no size gain.
fn compression_predicate() -> impl Predicate {
    DefaultPredicate::new().and(NotForContentType::const_new("application/octet-stream"))
}

/// The handler of one [`paths::ENDPOINTS`] entry. `None` only for
/// `/metrics`, which `create_router` serves through `telemetry`; any other
/// entry without a handler is a bug (and panics when the router is built).
fn internal_handler(method: &str, path: &str) -> Option<MethodRouter<Arc<MainAppState>>> {
    let handler = match (method, path) {
        ("POST", paths::SEKAI_API) => post(internal::post_sekai_api),
        ("POST", paths::SEKAI_IMAGE) => post(internal::post_sekai_image),
        ("POST", paths::LOGIN_PROBE) => post(internal::post_login_probe),
        ("POST", paths::GAME_STREAM) => post(internal::post_game_stream),
        ("POST", paths::ACCOUNTS) => post(internal::post_accounts),
        ("POST", paths::APP_IDENTITY) => post(internal::post_app_identity),
        ("GET", paths::MASTER_VERSION) => get(internal::get_master_version),
        ("GET", paths::MASTER_BUNDLE) => get(internal::get_master_bundle),
        ("GET", paths::MASTER_MANIFEST) => get(internal::get_master_manifest),
        ("POST", paths::MASTER_UPDATED) => post(internal::post_master_updated),
        ("GET", paths::EGRESS) => get(internal::get_egress),
        ("PUT", paths::EGRESS) => put(internal::put_egress),
        ("GET", paths::METRICS) => return None,
        _ => panic!("{method} {path} is in sekai_internal::paths::ENDPOINTS but has no handler"),
    };
    Some(handler)
}

/// The router of the public listener (`backend.host`/`backend.port`). It
/// carries `/internal/*` and `/metrics` too unless `backend.internal_listen`
/// is set, in which case those are only on [`create_internal_router`] and
/// answer 404 here.
pub fn create_router(state: Arc<MainAppState>) -> Router {
    START_TIME.get_or_init(Instant::now);
    let separate_internal = state.config.backend.internal_listen().is_some();

    let public_routes = Router::new()
        .route("/health", get(health_check))
        .route(
            "/image/{server}/mysekai-housing/{param1}/{param2}",
            get(image::get_mysekai_housing_thumbnail),
        )
        .route(
            "/image/{server}/custom-profile-card/thumbnail/{param1}/{param2}",
            get(image::get_custom_profile_card_thumbnail),
        )
        .route(
            "/image/{server}/blob/custom-music-score/full/{param1}/{param2}",
            get(image::get_custom_music_score),
        );

    // The mysekai image route is authenticated: unlike the other image routes
    // (CP-only, gated by unguessable 64-hex hashes), its Nuverse branch takes a
    // guessable numeric user_id/index and drives an authenticated game API call
    // with the shared bot account, so it must not be publicly reachable.
    let authed_image_routes = Router::new()
        .route(
            "/image/{server}/mysekai/{param1}/{param2}",
            get(image::get_mysekai_image),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    let api_routes = Router::new()
        .route("/{server}/{user_id}/profile", get(apis::get_user_profile))
        .route("/{server}/system", get(apis::get_system))
        .route("/{server}/information", get(apis::get_information))
        .route(
            "/{server}/user/mysekai/housing-competition/{housing_id}/list",
            get(apis::get_mysekai_housing_competition_list),
        )
        .route(
            "/{server}/user/mysekai/housing-competition/{housing_id}/mysekai-owner/{owner_user_id}/entry",
            post(apis::post_mysekai_housing_competition_entry),
        )
        .route(
            "/{server}/mysekai/housing-competition/back-number-top-list",
            get(apis::get_mysekai_housing_competition_back_number_top_list),
        )
        .route(
            "/{server}/mysekai/housing-competition/{competition_id}/back-number-list",
            get(apis::get_mysekai_housing_competition_back_number_list),
        )
        .route(
            "/{server}/user/{user_id}/custom-music-score/published/search/{score_id}",
            get(apis::get_custom_music_score_published_search),
        )
        .route(
            "/{server}/event/{event_id}/ranking-top100",
            get(apis::get_event_ranking_top100),
        )
        .route(
            "/{server}/event/{event_id}/ranking-border",
            get(apis::get_event_ranking_border),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    let mut routes = Router::new()
        .merge(public_routes)
        .merge(authed_image_routes);
    if !separate_internal {
        routes = routes.merge(internal_routes(&state));
    }
    let app = with_layers(routes.nest("/api", api_routes), state.clone());
    traced(if separate_internal {
        app
    } else {
        app.merge(metrics_routes(&state))
    })
}

/// The router of the internal listener (`backend.internal_listen`):
/// `/internal/*` and `/metrics` only, with the same layers and token checks
/// they have on the public listener when it is not set. `None` when it is
/// not set.
pub fn create_internal_router(state: Arc<MainAppState>) -> Option<Router> {
    START_TIME.get_or_init(Instant::now);
    state.config.backend.internal_listen()?;
    let app = with_layers(internal_routes(&state), state.clone());
    Some(traced(app.merge(metrics_routes(&state))))
}

/// The `path` of a request no route matched (a 404).
pub const UNMATCHED_ROUTE: &str = "<unmatched>";

/// The span a request runs in. Its one field, `path`, is the route
/// template the request matched (`/api/{server}/{user_id}/profile`,
/// `/internal/sekai-api`), or [`UNMATCHED_ROUTE`]: never the request URI,
/// so log lines carry no player ids and no query strings. Lines logged
/// while the request is handled show it after their own fields
/// (`sekai_http::logging`).
fn request_span(request: &axum::http::Request<axum::body::Body>) -> tracing::Span {
    let path = request
        .extensions()
        .get::<MatchedPath>()
        .map_or(UNMATCHED_ROUTE, MatchedPath::as_str);
    tracing::info_span!("request", path = %path)
}

/// Compression, then the state.
fn with_layers(routes: Router<Arc<MainAppState>>, state: Arc<MainAppState>) -> Router {
    routes
        // Compress responses when the client sends Accept-Encoding — both end
        // users and peer nodes forwarding over WAN links benefit; the default
        // predicate already skips small and incompressible (image) bodies.
        .layer(CompressionLayer::new().compress_when(compression_predicate()))
        .with_state(state)
}

/// Tracing around a listener's whole router, `/metrics` and the 404
/// fallback included (a layer added before a merge does not wrap the
/// fallback the merge keeps). A layer on the router runs after routing, so
/// the span sees the matched route (`request_span`).
fn traced(app: Router) -> Router {
    app.layer(TraceLayer::new_for_http().make_span_with(request_span))
}

/// Node-to-node endpoints, built from `sekai_internal::paths::ENDPOINTS`:
/// one group per capability, each behind that capability's check. The check
/// is a route layer, so it runs before a handler extracts its body; a
/// capability without a token answers 404, like an unknown route.
/// `/metrics` is [`metrics_routes`].
fn internal_routes(state: &MainAppState) -> Router<Arc<MainAppState>> {
    let internal_auth = Arc::new(state.config.backend.internal_auth());
    let mut internal_routes = Router::new();
    for capability in Capability::ALL {
        let mut group = Router::new();
        let mut routed = false;
        for (method, path, _) in paths::ENDPOINTS.iter().filter(|(_, _, c)| *c == capability) {
            if let Some(handler) = internal_handler(method, path) {
                group = group.route(path, handler);
                routed = true;
            }
        }
        if routed {
            internal_routes = internal_routes.merge(group.route_layer(
                sekai_internal::RequireCapability::new(internal_auth.clone(), capability),
            ));
        }
    }
    internal_routes
}

/// Prometheus scrape endpoint, gated like the internal routes: the `metrics`
/// capability token or the legacy internal token (404 when neither is set).
fn metrics_routes(state: &Arc<MainAppState>) -> Router {
    let metrics_refresh: crate::telemetry::Refresh = {
        let state = state.clone();
        Arc::new(move || refresh_metrics(&state))
    };
    crate::telemetry::router_any(
        state
            .config
            .backend
            .internal_auth()
            .accepted(Capability::Metrics)
            .into_iter()
            .map(str::to_string)
            .collect(),
        Some(metrics_refresh),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::*;
    use crate::{AppState, RequestCoalescer};

    fn empty_state() -> Arc<AppState> {
        Arc::new(AppState {
            config: serde_yaml::from_str("backend: {}").unwrap(),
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
        })
    }

    #[test]
    fn compression_skips_octet_streams_but_not_json() {
        use axum::http::{header, HeaderValue, Response};
        use tower_http::compression::predicate::Predicate;

        let predicate = compression_predicate();
        // Bodies above the default 32-byte size threshold, so only the
        // content type decides.
        let response = |content_type: &'static str| {
            let mut response = Response::new(axum::body::Body::from(vec![b'x'; 1024]));
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            response
        };
        assert!(predicate.should_compress(&response("application/json")));
        assert!(!predicate.should_compress(&response("application/octet-stream")));
        assert!(!predicate.should_compress(&response("image/png")));
    }

    // The process being up must not read as healthy while a region cannot
    // serve: no sessions, or logins refused behind the gate.
    #[tokio::test]
    async fn health_degrades_when_a_region_cannot_serve() {
        let root = std::env::temp_dir().join(format!("haruki_health_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut server: crate::config::ServerConfig = serde_yaml::from_str("{}").unwrap();
        server.aes_key_hex = "00112233445566778899aabbccddeeff".to_string();
        server.aes_iv_hex = "ffeeddccbbaa99887766554433221100".to_string();
        server.version_path = root.join("version.json").to_string_lossy().into_owned();
        let client = crate::client::SekaiClient::new(
            crate::config::ServerRegion::Cn,
            server,
            None,
            None,
            crate::client::SekaiClient::build_http_client(None).unwrap(),
            None,
        )
        .await
        .unwrap();
        let mut state = Arc::try_unwrap(empty_state()).ok().unwrap();
        state
            .clients
            .insert(crate::config::ServerRegion::Cn, Arc::new(client));
        // An enabled region whose client never initialised still shows up.
        state.config =
            serde_yaml::from_str("backend: {}\nservers:\n  jp: {enabled: true}\n  kr: {}").unwrap();
        let Json(health) = health_check(State(Arc::new(state))).await;
        assert_eq!(health.status, "degraded");
        assert_eq!(health.regions["jp"].sessions, 0);
        assert!(
            !health.regions.contains_key("kr"),
            "disabled regions are not local"
        );
        let cn = &health.regions["cn"];
        assert_eq!((cn.sessions, cn.egress.as_str()), (0, "default"));
        assert!(cn.primary && !cn.gated);
        let json = serde_json::to_value(&health).unwrap();
        assert_eq!(json["regions"]["cn"]["primary"], true);
        assert!(json["regions"]["cn"].get("lastSuccessAt").is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    // Router state is additive: existing fields and `status` keep their
    // meaning, a router-only region does not degrade the node.
    #[tokio::test]
    async fn health_lists_router_targets_without_changing_status() {
        // A node with simple JWT on (every production API node).
        let mut simple = Arc::try_unwrap(empty_state()).ok().unwrap();
        simple.auth = Arc::new(crate::auth::Auth::new(
            Some(crate::auth::SimpleJwtAuthenticator::new(
                "key".to_string(),
                crate::test_support::auth_db().await,
                Default::default(),
            )),
            None,
        ));
        let Json(empty) = health_check(State(Arc::new(simple))).await;
        let json = serde_json::to_value(&empty).unwrap();
        let keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["status", "version", "uptime_secs"],
            "no new keys when empty"
        );
        // Open mode (no auth scheme) adds `auth` and nothing else; `status`
        // keeps its meaning.
        let Json(open) = health_check(State(empty_state())).await;
        let json = serde_json::to_value(&open).unwrap();
        assert_eq!(json["status"], "ok");
        assert_eq!(json["auth"], serde_json::json!({"mode": "open"}));
        assert_eq!(json.as_object().unwrap().len(), 4);

        let mut state = Arc::try_unwrap(empty_state()).ok().unwrap();
        let upstreams = [crate::config::UpstreamConfig {
            url: "http://127.0.0.1:1".to_string(),
            token: "t".to_string(),
            priority: 0,
            name: "master".to_string(),
        }];
        let router = crate::upstream::RegionRouter::new(
            crate::config::ServerRegion::Kr,
            None,
            &upstreams,
            crate::upstream::build_internal_http_client().unwrap(),
        )
        .unwrap();
        state
            .routers
            .insert(crate::config::ServerRegion::Kr, Arc::new(router));
        let Json(health) = health_check(State(Arc::new(state))).await;
        assert_eq!(health.status, "ok");
        assert!(health.regions.is_empty());
        let json = serde_json::to_value(&health).unwrap();
        assert_eq!(
            json["routers"]["kr"],
            serde_json::json!([{
                "name": "master",
                "priority": 0,
                "kind": "remote",
                "breaker": "closed",
                "consecutiveFailures": 0
            }])
        );
    }

    // A failing producer is visible on /health (Phase 6) without changing
    // `status`: Kuma's `degraded` keyword keeps its meaning.
    #[tokio::test]
    async fn health_lists_producers_without_changing_status() {
        let state = empty_state();
        let jp = Arc::new(crate::updater::ProducerStatus::default());
        state
            .producers
            .insert(crate::config::ServerRegion::Jp, jp.clone());
        let Json(health) = health_check(State(state.clone())).await;
        let json = serde_json::to_value(&health).unwrap();
        assert_eq!(
            json["producers"],
            serde_json::json!({"jp": {"consecutiveFailures": 0}})
        );
        jp.record(
            &crate::updater::master::CheckOutcome::failed("download", Some("network_error")),
            None,
        );
        let Json(health) = health_check(State(state)).await;
        assert_eq!(health.status, "ok");
        let json = serde_json::to_value(&health).unwrap();
        let jp = &json["producers"]["jp"];
        assert_eq!(jp["lastResult"], "failed");
        assert_eq!(jp["consecutiveFailures"], 1);
        assert_eq!(jp["lastError"]["step"], "download");
        assert_eq!(jp["lastError"]["kind"], "network_error");
        assert!(jp["lastCheckAt"].as_u64().is_some());
    }

    // Redis or the master database down at startup no longer stops the
    // server; /health says so (and is `degraded`) until they answer, and
    // adds nothing once they have.
    #[tokio::test]
    async fn health_degrades_while_a_dependency_is_still_connecting() {
        let mut state = Arc::try_unwrap(empty_state()).ok().unwrap();
        state.redis = crate::db::RedisSlot::pending();
        state.master_db_pending = crate::db::PendingConnection::pending();
        let state = Arc::new(state);
        let Json(health) = health_check(State(state.clone())).await;
        assert_eq!(health.status, "degraded");
        let json = serde_json::to_value(&health).unwrap();
        assert_eq!(
            json["dependencies"],
            serde_json::json!({"masterDatabase": "connecting", "redis": "connecting"})
        );

        let mut state = Arc::try_unwrap(state).ok().unwrap();
        state.redis = crate::db::RedisSlot::default();
        state.master_db_pending = crate::db::PendingConnection::default();
        let Json(health) = health_check(State(Arc::new(state))).await;
        assert_eq!(health.status, "ok");
        assert!(serde_json::to_value(&health)
            .unwrap()
            .get("dependencies")
            .is_none());
    }

    async fn get_metrics(app: Router, auth: Option<&str>) -> axum::http::StatusCode {
        use tower::ServiceExt;
        let mut req = axum::http::Request::get("/metrics");
        if let Some(auth) = auth {
            req = req.header("authorization", auth);
        }
        app.oneshot(req.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn metrics_endpoint_follows_the_internal_token() {
        // No internal token: the endpoint does not exist.
        let app = create_router(empty_state());
        assert_eq!(get_metrics(app, Some("Bearer x")).await, 404);

        let mut state = Arc::try_unwrap(empty_state()).ok().unwrap();
        state.config.backend.internal_token = "secret".to_string();
        let app = create_router(Arc::new(state));
        assert_eq!(get_metrics(app.clone(), None).await, 401);
        assert_eq!(get_metrics(app.clone(), Some("Bearer wrong")).await, 401);
        assert_eq!(get_metrics(app, Some("Bearer secret")).await, 200);
    }

    async fn status_of(app: &Router, method: &str, path: &str) -> axum::http::StatusCode {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer secret")
            .body(axum::body::Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    fn state_listening(internal_listen: &str) -> Arc<AppState> {
        Arc::new(crate::test_support::app_state(&format!(
            "backend: {{internal_token: secret, internal_listen: '{internal_listen}'}}"
        )))
    }

    // Unset, everything stays on the one listener as before.
    #[tokio::test]
    async fn without_internal_listen_one_router_serves_everything() {
        let state = state_listening("");
        assert!(create_internal_router(state.clone()).is_none());
        let public = create_router(state);
        assert_eq!(status_of(&public, "GET", "/health").await, 200);
        assert_eq!(status_of(&public, "GET", paths::EGRESS).await, 200);
        assert_eq!(status_of(&public, "GET", "/metrics").await, 200);
    }

    // Set, /internal/* and /metrics exist only on the internal router; the
    // public one answers them like unknown routes, and the internal one
    // serves nothing else.
    #[tokio::test]
    async fn internal_listen_moves_internal_routes_and_metrics_off_the_public_router() {
        let state = state_listening("127.0.0.1:0");
        let public = create_router(state.clone());
        let internal = create_internal_router(state).expect("internal router");
        for (method, path) in [
            ("GET", paths::EGRESS),
            ("PUT", paths::EGRESS),
            ("POST", paths::SEKAI_API),
            ("POST", paths::ACCOUNTS),
            ("GET", "/internal/master/jp/version"),
            ("GET", "/metrics"),
        ] {
            assert_eq!(
                status_of(&public, method, path).await,
                404,
                "{method} {path}"
            );
        }
        assert_eq!(status_of(&public, "GET", "/health").await, 200);

        assert_eq!(status_of(&internal, "GET", paths::EGRESS).await, 200);
        assert_eq!(status_of(&internal, "GET", "/metrics").await, 200);
        assert_eq!(status_of(&internal, "GET", "/health").await, 404);
        assert_eq!(status_of(&internal, "GET", "/api/jp/system").await, 404);
        // The token checks come along unchanged.
        use tower::ServiceExt;
        let unauthorized = internal
            .oneshot(
                axum::http::Request::get(paths::EGRESS)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), 401);
    }

    /// The `request` spans `app` opened for `GET uri`.
    async fn request_spans(app: &Router, uri: &str) -> Vec<crate::test_support::CapturedSpan> {
        use tower::ServiceExt as _;
        let capture = crate::test_support::SpanCapture::default();
        let _guard = capture.install();
        let request = axum::http::Request::builder()
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        // The span lives until the body is done.
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        capture
            .spans()
            .into_iter()
            .filter(|span| span.name == "request")
            .collect()
    }

    // Log lines inside a request carry the route template, never the player
    // id in the URI or its query string.
    #[tokio::test]
    async fn the_request_span_records_the_route_template_not_the_uri() {
        let app = create_router(empty_state());
        let spans = request_spans(&app, "/api/jp/123456789/profile?cache=false").await;
        assert_eq!(spans.len(), 1, "{spans:?}");
        assert_eq!(
            spans[0].field("path"),
            Some("/api/{server}/{user_id}/profile")
        );
        assert_eq!(spans[0].fields.len(), 1, "{spans:?}");

        let spans = request_spans(
            &app,
            "/api/jp/user/987654321/custom-music-score/published/search/42",
        )
        .await;
        assert_eq!(
            spans[0].field("path"),
            Some("/api/{server}/user/{user_id}/custom-music-score/published/search/{score_id}")
        );

        let spans = request_spans(&app, "/internal/egress").await;
        assert_eq!(spans[0].field("path"), Some("/internal/egress"));
        let spans = request_spans(&app, "/metrics").await;
        assert_eq!(spans[0].field("path"), Some("/metrics"));

        let spans = request_spans(&app, "/user/123456789/nothing-here?token=secret").await;
        assert_eq!(spans[0].field("path"), Some(UNMATCHED_ROUTE));

        for uri in ["/api/jp/123456789/profile", "/user/123456789/x"] {
            for span in request_spans(&app, uri).await {
                for (name, value) in &span.fields {
                    assert!(!value.contains("123456789"), "{name}={value}");
                }
            }
        }
    }

    // The internal listener's router runs requests in the same span.
    #[tokio::test]
    async fn the_internal_listener_records_route_templates_too() {
        let app = create_internal_router(state_listening("127.0.0.1:0")).unwrap();
        let spans = request_spans(&app, "/internal/egress").await;
        assert_eq!(spans[0].field("path"), Some("/internal/egress"));
        let spans = request_spans(&app, "/api/jp/123456789/profile").await;
        assert_eq!(spans[0].field("path"), Some(UNMATCHED_ROUTE));
    }

    #[tokio::test]
    async fn health_reports_version_and_router_builds_all_layers() {
        let Json(health) = health_check(State(empty_state())).await;
        assert_eq!(health.status, "ok");
        assert_eq!(health.version, env!("CARGO_PKG_VERSION"));
        assert!(health.regions.is_empty());
        let _router = create_router(empty_state());
        let Json(second) = health_check(State(empty_state())).await;
        assert!(second.uptime_secs >= health.uptime_secs);
    }
}
