use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{json, Value as JsonValue};

use crate::config::ServerRegion;
use crate::error::AppError;
use crate::AppState;

pub struct ApiResponse {
    status: StatusCode,
    body: JsonValue,
}

/// `?cache=false` makes one request skip the response cache: the game is
/// asked (through the same single-flight slot as everyone else) and the
/// answer replaces the cached one. Absent or `true` uses the cache.
#[derive(Debug, Default, Deserialize)]
pub struct CacheQuery {
    #[serde(default)]
    pub cache: Option<String>,
}

impl CacheQuery {
    fn read_cache(&self) -> Result<bool, AppError> {
        parse_optional_bool(self.cache.as_deref(), "cache", true)
    }
}

#[derive(Debug, Deserialize)]
pub struct MySekaiHousingCompetitionListQuery {
    #[serde(rename = "isLottery", default)]
    pub is_lottery: Option<String>,
    #[serde(default)]
    pub cache: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MySekaiHousingCompetitionEntryQuery {
    #[serde(rename = "isBackNumber", default)]
    pub is_back_number: Option<String>,
    #[serde(rename = "mysekaiOwnerUserSubmittedAt")]
    pub mysekai_owner_user_submitted_at: i64,
}

impl IntoResponse for ApiResponse {
    fn into_response(self) -> Response {
        let json = sonic_rs::to_string(&self.body).unwrap_or_else(|_| "{}".to_string());
        (self.status, [("content-type", "application/json")], json).into_response()
    }
}

fn get_router(
    state: &AppState,
    server: &str,
) -> Result<Arc<crate::upstream::RegionRouter>, AppError> {
    let region: ServerRegion = server
        .parse()
        .map_err(|_| AppError::InvalidServerRegion(server.to_string()))?;

    state
        .routers
        .get(&region)
        .cloned()
        .ok_or(AppError::NoClientAvailable)
}

async fn proxy_game_api(
    state: &AppState,
    server: &str,
    path: &str,
) -> Result<ApiResponse, AppError> {
    let router = get_router(state, server)?;
    let (data, status) = router.get_game_api(path, None).await?;

    Ok(ApiResponse {
        status: StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
        body: data,
    })
}

fn json_string_response(status: StatusCode, json: String) -> Response {
    (status, [("content-type", "application/json")], json).into_response()
}

/// Resolve the cache windows for a region; regions without config (or an
/// unparsable server segment, which the router lookup rejects later anyway)
/// get the defaults.
fn cache_ttls(state: &AppState, server: &str) -> crate::config::CacheTtlConfig {
    server
        .parse::<ServerRegion>()
        .ok()
        .and_then(|region| state.config.servers.get(&region))
        .map(|s| s.cache_ttls.clone())
        .unwrap_or_default()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Cache entries are `<fresh_until_ms>|<json>`: the Redis TTL spans freshness
/// plus the stale window, and the embedded timestamp splits the two so a read
/// can tell a fresh hit from a stale one (undecodable entries read as a miss).
fn encode_cache_entry(fresh_until_ms: u64, json: &str) -> String {
    format!("{fresh_until_ms}|{json}")
}

fn decode_cache_entry(entry: &str) -> Option<(u64, &str)> {
    let (fresh_until, json) = entry.split_once('|')?;
    Some((fresh_until.parse().ok()?, json))
}

/// How one cached read behaves.
#[derive(Clone, Copy)]
struct CachePolicy {
    /// The `cache` label of this endpoint's cache metrics.
    kind: &'static str,
    /// Freshness window in seconds; 0 turns the cache off for the endpoint.
    ttl_secs: f64,
    /// How long past the freshness window an entry may still be served while
    /// it is refreshed in the background; 0 never serves stale data.
    max_stale_secs: f64,
    /// Whether this request may be answered from the cache (`?cache=false`
    /// clears it).
    read: bool,
    /// A query parameter the game call carries. It is part of the cache
    /// key: different values are different responses.
    param: Option<(&'static str, &'static str)>,
    /// Applied to a successful body before it is serialized and cached.
    normalize: Option<fn(ServerRegion, &mut JsonValue)>,
}

/// `proxy_game_api` with a stale-while-revalidate Redis response cache for
/// read-only endpoints whose answer does not depend on the calling account
/// (ranking / system / information, profile, housing list). A fresh hit
/// returns the cached JSON directly, skipping the upstream call, AES decrypt,
/// Nuverse restore, re-serialization, and the per-account request lock. A
/// stale hit (past the freshness window but inside `max_stale`) still returns
/// immediately and refreshes in the background, so downstream latency never
/// couples to upstream latency and a struggling upstream is masked until the
/// stale window runs out. The cache key omits any account (the path keeps the
/// literal `{userId}` placeholder), so all callers share one entry. Only
/// successful (200) responses are cached.
async fn cache_get(state: &AppState, key: &str) -> Option<String> {
    let mut conn = state.redis.get()?.clone();
    redis::AsyncCommands::get::<_, Option<String>>(&mut conn, key)
        .await
        .ok()
        .flatten()
}

async fn cache_set(state: &AppState, key: &str, json: &str, ttl_secs: f64, max_stale_secs: f64) {
    if let Some(redis) = state.redis.get() {
        let mut conn = redis.clone();
        let entry = encode_cache_entry(now_ms() + (ttl_secs * 1000.0) as u64, json);
        // Redis eviction only needs second granularity; freshness is decided by
        // the embedded millisecond deadline. Round up so a sub-second window
        // still stores the entry.
        let expiry_secs = ((ttl_secs + max_stale_secs).ceil() as u64).max(1);
        let _: Result<(), redis::RedisError> =
            redis::AsyncCommands::set_ex(&mut conn, key, entry, expiry_secs).await;
    }
}

/// Leader-side fetch: call upstream, serialize once, and populate the cache
/// (200 only) inside the in-flight window, so requests arriving between slot
/// release and SETEX completion still hit the cache instead of stampeding
/// upstream. `ttl_secs == 0` disables caching for the endpoint entirely.
async fn fetch_and_cache(
    state: &AppState,
    server: &str,
    path: &str,
    cache_key: &str,
    policy: CachePolicy,
) -> Result<(u16, Arc<str>), AppError> {
    let router = get_router(state, server)?;
    let params = policy
        .param
        .map(|(name, value)| HashMap::from([(name.to_string(), value.to_string())]));
    let (mut body, status) = router.get_game_api(path, params.as_ref()).await?;
    if let (Some(normalize), true, Ok(region)) = (
        policy.normalize,
        (200..300).contains(&status),
        server.parse::<ServerRegion>(),
    ) {
        normalize(region, &mut body);
    }
    let json: Arc<str> = Arc::from(sonic_rs::to_string(&body).unwrap_or_else(|_| "{}".to_string()));
    if status == 200 && policy.ttl_secs > 0.0 {
        cache_set(
            state,
            cache_key,
            &json,
            policy.ttl_secs,
            policy.max_stale_secs,
        )
        .await;
    }
    Ok((status, json))
}

/// Kick off a background refresh for a stale entry. Deduplicated through the
/// coalescer: concurrent stale hits join the same in-flight upstream call, so
/// a stale key costs at most one upstream request at a time.
fn spawn_revalidation(
    state: &Arc<AppState>,
    server: &str,
    path: &str,
    cache_key: &str,
    policy: CachePolicy,
) {
    let state = state.clone();
    let server = server.to_string();
    let path = path.to_string();
    let cache_key = cache_key.to_string();
    tokio::spawn(async move {
        let (outcome, is_leader) = state
            .coalescer
            .coalesce(&cache_key, || {
                fetch_and_cache(&state, &server, &path, &cache_key, policy)
            })
            .await;
        if is_leader {
            if let Err(e) = outcome {
                tracing::debug!("Background revalidation of {} failed: {}", cache_key, e);
            }
        }
    });
}

async fn proxy_game_api_cached(
    state: &Arc<AppState>,
    server: &str,
    path: &str,
    policy: CachePolicy,
) -> Result<Response, AppError> {
    let cache_key = match policy.param {
        Some((name, value)) => format!("haruki_sekai_resp:{server}:{path}?{name}={value}"),
        None => format!("haruki_sekai_resp:{server}:{path}"),
    };
    // Metrics only for a known region: the segment is caller input.
    let region = server.parse::<ServerRegion>().ok();
    let record = |result: &'static str| {
        if let Some(region) = region {
            crate::telemetry::api_cache(region, policy.kind, result);
        }
    };

    if policy.read && policy.ttl_secs > 0.0 {
        if let Some(entry) = cache_get(state, &cache_key).await {
            if let Some((fresh_until_ms, json)) = decode_cache_entry(&entry) {
                let fresh = now_ms() < fresh_until_ms;
                if fresh || policy.max_stale_secs > 0.0 {
                    if !fresh {
                        spawn_revalidation(state, server, path, &cache_key, policy);
                    }
                    record(if fresh { "hit" } else { "stale" });
                    return Ok(json_string_response(StatusCode::OK, json.to_string()));
                }
                // Past its window on an endpoint that never serves stale
                // data (the key outlives the window by under a second).
            }
        }
    }

    // An endpoint with no window and no stale allowance is a plain proxy
    // call: nothing is stored, and callers do not share a call or its error.
    if policy.ttl_secs <= 0.0 && policy.max_stale_secs <= 0.0 {
        record("disabled");
        let (status, json) = fetch_and_cache(state, server, path, &cache_key, policy).await?;
        return Ok(json_string_response(
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            json.to_string(),
        ));
    }

    // Miss, undecodable or expired entry, or a caller that opted out of the cache:
    // coalesce concurrent callers onto a single upstream call; followers
    // await and share the leader's outcome (success or failure). An opted-out
    // caller that joins a call already in flight gets that call's answer
    // rather than starting a second one: it comes from the game, not from
    // the cache, but was requested when the first caller arrived.
    record(if policy.read { "miss" } else { "bypass" });
    let (outcome, is_leader) = state
        .coalescer
        .coalesce(&cache_key, || {
            fetch_and_cache(state, server, path, &cache_key, policy)
        })
        .await;
    if let (Some(region), false) = (region, is_leader) {
        crate::telemetry::api_cache_coalesced(region, policy.kind);
    }

    let (status, json) = outcome?;
    Ok(json_string_response(
        StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
        json.to_string(),
    ))
}

async fn proxy_post_game_api_body<T: serde::Serialize>(
    state: &AppState,
    server: &str,
    path: &str,
    body: &T,
) -> Result<ApiResponse, AppError> {
    let router = get_router(state, server)?;
    let (data, status) = router.post_game_api_body(path, body, None).await?;

    Ok(ApiResponse {
        status: StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
        body: data,
    })
}

fn parse_optional_bool(value: Option<&str>, name: &str, default: bool) -> Result<bool, AppError> {
    match value {
        None | Some("") => Ok(default),
        Some(value) => match value.to_ascii_lowercase().as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(AppError::ParseError(format!(
                "{} must be true or false",
                name
            ))),
        },
    }
}

fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub async fn get_user_profile(
    State(state): State<Arc<AppState>>,
    axum::Extension(auth_user): axum::Extension<Option<crate::api::middleware::AuthUser>>,
    Path((server, user_id)): Path<(String, String)>,
    Query(query): Query<CacheQuery>,
) -> Result<Response, AppError> {
    if !user_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::ParseError("user_id must be numeric".to_string()));
    }
    if let Some(user) = auth_user {
        tracing::debug!("User {} requesting profile for {}", user.id, user_id);
    }
    let path = format!("/user/{{userId}}/{}/profile", user_id);
    // Nuverse userHonors/userProfileHonors array->dict restoration is handled by
    // the schema bundle inside get_game_api (restore_nuverse_api_response), so no
    // endpoint-specific fixup is needed here.
    //
    // The short window only absorbs repeats of the same profile arriving
    // within seconds of each other; it is never served stale.
    let policy = CachePolicy {
        kind: "profile",
        ttl_secs: cache_ttls(&state, &server).profile,
        max_stale_secs: 0.0,
        read: query.read_cache()?,
        param: None,
        normalize: None,
    };
    proxy_game_api_cached(&state, &server, &path, policy).await
}

/// The policy of the endpoints that serve stale data while refreshing.
fn swr_policy(
    kind: &'static str,
    ttl_secs: f64,
    max_stale_secs: f64,
    query: &CacheQuery,
) -> Result<CachePolicy, AppError> {
    Ok(CachePolicy {
        kind,
        ttl_secs,
        max_stale_secs,
        read: query.read_cache()?,
        param: None,
        normalize: None,
    })
}

pub async fn get_system(
    State(state): State<Arc<AppState>>,
    Path(server): Path<String>,
    Query(query): Query<CacheQuery>,
) -> Result<Response, AppError> {
    let ttls = cache_ttls(&state, &server);
    let policy = swr_policy("system", ttls.static_endpoints, ttls.max_stale, &query)?;
    proxy_game_api_cached(&state, &server, "/system", policy).await
}

pub async fn get_information(
    State(state): State<Arc<AppState>>,
    Path(server): Path<String>,
    Query(query): Query<CacheQuery>,
) -> Result<Response, AppError> {
    let ttls = cache_ttls(&state, &server);
    let policy = swr_policy("information", ttls.static_endpoints, ttls.max_stale, &query)?;
    proxy_game_api_cached(&state, &server, "/information", policy).await
}

fn normalize_housing_response(
    server: &str,
    mut response: ApiResponse,
) -> Result<ApiResponse, AppError> {
    let region = server
        .parse()
        .map_err(|_| AppError::InvalidServerRegion(server.to_string()))?;
    if response.status.is_success() {
        crate::client::housing::normalize_thumbnails(region, &mut response.body);
    }
    Ok(response)
}

pub async fn get_mysekai_housing_competition_list(
    State(state): State<Arc<AppState>>,
    Path((server, housing_id)): Path<(String, String)>,
    Query(query): Query<MySekaiHousingCompetitionListQuery>,
) -> Result<Response, AppError> {
    if !housing_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::ParseError(
            "housing_id must be numeric".to_string(),
        ));
    }

    let is_lottery = parse_optional_bool(query.is_lottery.as_deref(), "isLottery", true)?;
    let path = format!(
        "/user/{{userId}}/mysekai/housing-competition/{}/list",
        housing_id
    );
    let policy = CachePolicy {
        kind: "housing_list",
        // A lottery list is a draw: every call gets its own, so only the
        // full list is reused.
        ttl_secs: if is_lottery {
            0.0
        } else {
            cache_ttls(&state, &server).housing_list
        },
        max_stale_secs: 0.0,
        read: parse_optional_bool(query.cache.as_deref(), "cache", true)?,
        param: Some(("isLottery", if is_lottery { "True" } else { "False" })),
        normalize: Some(crate::client::housing::normalize_thumbnails),
    };
    proxy_game_api_cached(&state, &server, &path, policy).await
}

pub async fn post_mysekai_housing_competition_entry(
    State(state): State<Arc<AppState>>,
    Path((server, housing_id, owner_user_id)): Path<(String, String, String)>,
    Query(query): Query<MySekaiHousingCompetitionEntryQuery>,
) -> Result<ApiResponse, AppError> {
    if !housing_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::ParseError(
            "housing_id must be numeric".to_string(),
        ));
    }
    if !owner_user_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::ParseError(
            "owner_user_id must be numeric".to_string(),
        ));
    }

    let is_back_number =
        parse_optional_bool(query.is_back_number.as_deref(), "isBackNumber", false)?;
    let body = json!({
        "isBackNumber": is_back_number,
        "mysekaiOwnerUserSubmittedAt": query.mysekai_owner_user_submitted_at,
    });
    let path = format!(
        "/user/{{userId}}/mysekai/housing-competition/{}/mysekai-owner/{}/entry",
        housing_id, owner_user_id
    );

    normalize_housing_response(
        &server,
        proxy_post_game_api_body(&state, &server, &path, &body).await?,
    )
}

pub async fn get_mysekai_housing_competition_back_number_top_list(
    State(state): State<Arc<AppState>>,
    Path(server): Path<String>,
) -> Result<ApiResponse, AppError> {
    normalize_housing_response(
        &server,
        proxy_game_api(
            &state,
            &server,
            "/user/{userId}/mysekai/housing-competition/back-number-top-list",
        )
        .await?,
    )
}

pub async fn get_mysekai_housing_competition_back_number_list(
    State(state): State<Arc<AppState>>,
    Path((server, competition_id)): Path<(String, String)>,
) -> Result<ApiResponse, AppError> {
    if !competition_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::ParseError(
            "competition_id must be numeric".to_string(),
        ));
    }
    let path = format!(
        "/user/{{userId}}/mysekai/housing-competition/{}/back-number-list",
        competition_id
    );
    normalize_housing_response(&server, proxy_game_api(&state, &server, &path).await?)
}

pub async fn get_custom_music_score_published_search(
    State(state): State<Arc<AppState>>,
    Path((server, user_id, score_id)): Path<(String, String, String)>,
) -> Result<ApiResponse, AppError> {
    let user_path = match user_id.as_str() {
        "%user_id" | "%25user_id" | "{userId}" => "{userId}",
        value if value.chars().all(|c| c.is_ascii_digit()) => value,
        _ => {
            return Err(AppError::ParseError(
                "user_id must be numeric or %user_id".to_string(),
            ));
        }
    };
    let trimmed_score_id = score_id.trim();
    if trimmed_score_id.is_empty() {
        return Err(AppError::ParseError("score_id is empty".to_string()));
    }
    // Reject dot segments: '.' is unreserved in encode_path_segment, so "." / ".."
    // would survive into the upstream URL where reqwest's WHATWG URL parser
    // collapses them, steering the authenticated request to a different endpoint.
    if matches!(trimmed_score_id, "." | "..") {
        return Err(AppError::ParseError(
            "score_id must not be a dot segment".to_string(),
        ));
    }
    let path = format!(
        "/user/{}/custom-music-score/published/search/{}",
        user_path,
        encode_path_segment(&score_id)
    );
    proxy_game_api(&state, &server, &path).await
}

pub async fn get_event_ranking_top100(
    State(state): State<Arc<AppState>>,
    Path((server, event_id)): Path<(String, String)>,
    Query(query): Query<CacheQuery>,
) -> Result<Response, AppError> {
    if !event_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::ParseError("event_id must be numeric".to_string()));
    }
    let path = format!(
        "/user/{{userId}}/event/{}/ranking?rankingViewType=top100",
        event_id
    );
    let ttls = cache_ttls(&state, &server);
    let policy = swr_policy(
        "ranking_top100",
        ttls.ranking_top100,
        ttls.max_stale,
        &query,
    )?;
    proxy_game_api_cached(&state, &server, &path, policy).await
}

pub async fn get_event_ranking_border(
    State(state): State<Arc<AppState>>,
    Path((server, event_id)): Path<(String, String)>,
    Query(query): Query<CacheQuery>,
) -> Result<Response, AppError> {
    if !event_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::ParseError("event_id must be numeric".to_string()));
    }
    let path = ranking_border_path(&server, &event_id);
    let ttls = cache_ttls(&state, &server);
    let policy = swr_policy(
        "ranking_border",
        ttls.ranking_border,
        ttls.max_stale,
        &query,
    )?;
    proxy_game_api_cached(&state, &server, &path, policy).await
}

/// Nuverse servers (tw/kr/cn) moved the border endpoint under `/user/{userId}`
/// with the 6.4.0 client; the old `/event/{id}/ranking-border` is a 404 there.
fn ranking_border_path(server: &str, event_id: &str) -> String {
    let nuverse = server
        .parse::<ServerRegion>()
        .map(|region| !region.is_cp_server())
        .unwrap_or(false);
    if nuverse {
        format!("/user/{{userId}}/event/{}/ranking-border", event_id)
    } else {
        format!("/event/{}/ranking-border", event_id)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn housing_response_normalization_preserves_status_and_errors() {
        let path = format!("{}/12345678-1234-1234-1234-123456789abc", "a".repeat(64));
        let body = json!({"results":[{"thumbnailPath":format!("https://mk-prod-tos.tos-cn-shanghai.volces.com/image/mysekai-housing-competition/thumbnail/{path}")}]});
        let ok = normalize_housing_response(
            "cn",
            ApiResponse {
                status: StatusCode::OK,
                body: body.clone(),
            },
        )
        .unwrap();
        assert_eq!(ok.body["results"][0]["thumbnailPath"], path);
        let failure = normalize_housing_response(
            "cn",
            ApiResponse {
                status: StatusCode::BAD_REQUEST,
                body: body.clone(),
            },
        )
        .unwrap();
        assert_eq!(failure.status, StatusCode::BAD_REQUEST);
        assert_eq!(failure.body, body);
        assert!(normalize_housing_response(
            "bad",
            ApiResponse {
                status: StatusCode::OK,
                body: json!({})
            }
        )
        .is_err());
    }

    #[test]
    fn ranking_border_path_is_user_scoped_on_nuverse() {
        for server in ["tw", "kr", "cn", "CN"] {
            assert_eq!(
                super::ranking_border_path(server, "180"),
                "/user/{userId}/event/180/ranking-border"
            );
        }
        for server in ["jp", "en", "unknown"] {
            assert_eq!(
                super::ranking_border_path(server, "218"),
                "/event/218/ranking-border"
            );
        }
    }

    use axum::body::{to_bytes, Body};
    use axum::extract::{Path, Query, State};
    use axum::http::Response as AxumResponse;
    use axum::response::IntoResponse;
    use axum::Router;

    use super::*;
    use crate::config::{Config, ServerRegion, UpstreamConfig};
    use crate::upstream::{build_internal_http_client, InternalApiResponse, RegionRouter};
    use crate::RequestCoalescer;

    fn no_cache() -> CacheQuery {
        CacheQuery {
            cache: Some("false".to_string()),
        }
    }

    async fn body_json(response: Response) -> JsonValue {
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    async fn response_handler() -> AxumResponse<Body> {
        let envelope = InternalApiResponse {
            ok: true,
            status: Some(200),
            data: Some(json!({"proxied": true})),
            kind: None,
            message: None,
        };
        AxumResponse::builder()
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&envelope).unwrap()))
            .unwrap()
    }

    async fn state_with_router() -> (Arc<AppState>, tokio::task::JoinHandle<()>) {
        let app = Router::new().fallback(response_handler);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let upstream = UpstreamConfig {
            url: format!("http://{address}"),
            token: "token".to_string(),
            priority: 0,
            name: "mock".to_string(),
        };
        let router = RegionRouter::new(
            ServerRegion::Jp,
            None,
            &[upstream],
            build_internal_http_client().unwrap(),
        )
        .unwrap();
        let config: Config = serde_yaml::from_str("backend: {}").unwrap();
        let state = AppState {
            config,
            clients: HashMap::new(),
            routers: HashMap::from([(ServerRegion::Jp, Arc::new(router))]),
            syncers: HashMap::new(),
            version_locks: HashMap::new(),
            db: None,
            master_db: None,
            master_db_pending: Default::default(),
            redis: Default::default(),
            jwt_secret: None,
            coalescer: Arc::new(RequestCoalescer::default()),
        };
        (Arc::new(state), server)
    }

    #[test]
    fn cache_entries_round_trip_and_reject_garbage() {
        let entry = encode_cache_entry(1234, r#"{"a":1}"#);
        assert_eq!(decode_cache_entry(&entry), Some((1234, r#"{"a":1}"#)));
        // JSON containing '|' still round-trips: only the first separator splits.
        let entry = encode_cache_entry(5, r#"{"a":"x|y"}"#);
        assert_eq!(decode_cache_entry(&entry), Some((5, r#"{"a":"x|y"}"#)));
        assert_eq!(decode_cache_entry("no-separator"), None);
        assert_eq!(decode_cache_entry("xyz|{}"), None);
        // Pre-SWR entries (raw JSON) read as a miss and get overwritten.
        assert_eq!(decode_cache_entry(r#"{"a":1}"#), None);
    }

    /// The shared Redis stand-in (`test_support::fake_redis`): its manager
    /// and the map it serves.
    async fn fake_redis() -> (
        redis::aio::ConnectionManager,
        crate::test_support::RedisStore,
    ) {
        let fake = crate::test_support::fake_redis().await;
        (fake.manager, fake.store)
    }

    /// A router whose upstream numbers its answers and records each request.
    async fn counting_state(
        config: &str,
    ) -> (
        Arc<AppState>,
        Arc<parking_lot::Mutex<HashMap<String, String>>>,
        Arc<parking_lot::Mutex<Vec<String>>>,
    ) {
        let requests = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let seen = requests.clone();
        let app = Router::new().fallback(move |body: String| {
            let seen = seen.clone();
            async move {
                let n = {
                    let mut seen = seen.lock();
                    seen.push(body);
                    seen.len()
                };
                let envelope = InternalApiResponse {
                    ok: true,
                    status: Some(200),
                    data: Some(json!({"n": n, "thumbnailPath": "kept"})),
                    kind: None,
                    message: None,
                };
                AxumResponse::builder()
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&envelope).unwrap()))
                    .unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let upstream = UpstreamConfig {
            url: format!("http://{address}"),
            token: "token".to_string(),
            priority: 0,
            name: "mock".to_string(),
        };
        let router = RegionRouter::new(
            ServerRegion::Jp,
            None,
            &[upstream],
            build_internal_http_client().unwrap(),
        )
        .unwrap();
        let (redis, store) = fake_redis().await;
        let state = AppState {
            config: serde_yaml::from_str(config).unwrap(),
            clients: HashMap::new(),
            routers: HashMap::from([(ServerRegion::Jp, Arc::new(router))]),
            syncers: HashMap::new(),
            version_locks: HashMap::new(),
            db: None,
            master_db: None,
            master_db_pending: Default::default(),
            redis: crate::db::RedisSlot::connected(redis),
            jwt_secret: None,
            coalescer: Arc::new(RequestCoalescer::default()),
        };
        (Arc::new(state), store, requests)
    }

    #[tokio::test]
    async fn cache_parameter_decides_whether_the_cache_is_read() {
        let (state, store, requests) = counting_state("backend: {}").await;
        let profile = |cache: Option<&str>| {
            let state = state.clone();
            let query = CacheQuery {
                cache: cache.map(str::to_string),
            };
            async move {
                let response = get_user_profile(
                    State(state),
                    axum::Extension(None),
                    Path(("jp".to_string(), "42".to_string())),
                    Query(query),
                )
                .await
                .unwrap();
                body_json(response).await["n"].as_u64().unwrap()
            }
        };
        // Default and an explicit `true` use the cache.
        assert_eq!(profile(None).await, 1);
        assert_eq!(profile(None).await, 1);
        assert_eq!(profile(Some("true")).await, 1);
        // `false` asks the game and replaces the entry for everyone else.
        assert_eq!(profile(Some("false")).await, 2);
        assert_eq!(profile(Some("False")).await, 3);
        assert_eq!(profile(None).await, 3);
        assert_eq!(requests.lock().len(), 3);
        let key = "haruki_sekai_resp:jp:/user/{userId}/42/profile";
        assert!(store.lock().contains_key(key));

        // Past its window a profile is fetched again, never served stale...
        store
            .lock()
            .insert(key.to_string(), encode_cache_entry(1, "{\"n\":0}"));
        assert_eq!(profile(None).await, 4);
        // ...while the ranking is served stale and refreshed behind it.
        let top100 = || {
            let state = state.clone();
            async move {
                let response = get_event_ranking_top100(
                    State(state),
                    Path(("jp".to_string(), "9".to_string())),
                    Query(CacheQuery::default()),
                )
                .await
                .unwrap();
                body_json(response).await["n"].as_u64().unwrap()
            }
        };
        assert_eq!(top100().await, 5);
        let ranking_key = store
            .lock()
            .keys()
            .find(|k| k.contains("ranking"))
            .cloned()
            .unwrap();
        store
            .lock()
            .insert(ranking_key.clone(), encode_cache_entry(1, "{\"n\":0}"));
        assert_eq!(top100().await, 0);
        for _ in 0..100 {
            if requests.lock().len() == 6 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(requests.lock().len(), 6);

        // Only the full housing list is reused (a lottery list is a new
        // draw each call), and the flag still travels as a request parameter.
        let list = |lottery: &str| {
            let state = state.clone();
            let query = MySekaiHousingCompetitionListQuery {
                is_lottery: Some(lottery.to_string()),
                cache: None,
            };
            async move {
                let response = get_mysekai_housing_competition_list(
                    State(state),
                    Path(("jp".to_string(), "3".to_string())),
                    Query(query),
                )
                .await
                .unwrap();
                body_json(response).await["n"].as_u64().unwrap()
            }
        };
        assert_eq!(list("false").await, 7);
        assert_eq!(list("true").await, 8);
        assert_eq!(list("false").await, 7);
        assert_eq!(list("true").await, 9);
        let sent = requests.lock().clone();
        let params =
            |i: usize| serde_json::from_str::<JsonValue>(&sent[i]).unwrap()["params"].clone();
        assert_eq!(params(6), json!({"isLottery": "False"}));
        assert_eq!(params(7), json!({"isLottery": "True"}));
        assert_eq!(params(0), JsonValue::Null);
        let base = "haruki_sekai_resp:jp:/user/{userId}/mysekai/housing-competition/3/list";
        let cached = |value: &str| {
            store
                .lock()
                .contains_key(&format!("{base}?isLottery={value}"))
        };
        assert!(cached("False") && !cached("True"));
    }

    #[tokio::test]
    async fn cache_results_are_counted_per_endpoint() {
        use crate::telemetry::{names, testing};
        let capture = testing::capture();
        let (state, store, _requests) = counting_state("backend: {}").await;
        let profile = |cache: Option<&str>| {
            let state = state.clone();
            let query = CacheQuery {
                cache: cache.map(str::to_string),
            };
            async move {
                get_user_profile(
                    State(state),
                    axum::Extension(None),
                    Path(("jp".to_string(), "42".to_string())),
                    Query(query),
                )
                .await
                .unwrap();
            }
        };
        profile(None).await;
        profile(None).await;
        profile(Some("false")).await;
        let jp = ("region", "jp");
        let count = |cache, result| {
            capture.counter(
                names::API_CACHE_REQUESTS,
                &[jp, ("cache", cache), ("result", result)],
            )
        };
        assert_eq!(
            (
                count("profile", "miss"),
                count("profile", "hit"),
                count("profile", "bypass")
            ),
            (1, 1, 1)
        );

        let top100 = || {
            let state = state.clone();
            async move {
                get_event_ranking_top100(
                    State(state),
                    Path(("jp".to_string(), "9".to_string())),
                    Query(CacheQuery::default()),
                )
                .await
                .unwrap();
            }
        };
        top100().await;
        let ranking_key = store
            .lock()
            .keys()
            .find(|k| k.contains("ranking"))
            .cloned()
            .unwrap();
        store
            .lock()
            .insert(ranking_key, encode_cache_entry(1, "{\"n\":0}"));
        top100().await;
        assert_eq!(count("ranking_top100", "stale"), 1);

        get_mysekai_housing_competition_list(
            State(state.clone()),
            Path(("jp".to_string(), "3".to_string())),
            Query(MySekaiHousingCompetitionListQuery {
                is_lottery: Some("true".to_string()),
                cache: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(count("housing_list", "disabled"), 1);

        // An unknown region segment is caller input: no series for it.
        let _ = get_system(
            State(state.clone()),
            Path("xx".to_string()),
            Query(CacheQuery::default()),
        )
        .await;
        assert_eq!(
            capture.counter(names::API_CACHE_REQUESTS, &[("region", "xx")]),
            0
        );
    }

    #[tokio::test]
    async fn a_zero_window_turns_an_endpoint_cache_off() {
        let (state, store, requests) =
            counting_state("backend: {}\nservers:\n  jp:\n    cache_ttls:\n      profile: 0\n")
                .await;
        for expected in 1..=2u64 {
            let response = get_user_profile(
                State(state.clone()),
                axum::Extension(None),
                Path(("jp".to_string(), "42".to_string())),
                Query(CacheQuery::default()),
            )
            .await
            .unwrap();
            assert_eq!(body_json(response).await["n"], expected);
        }
        assert_eq!(requests.lock().len(), 2);
        assert!(store.lock().is_empty());
    }

    #[tokio::test]
    async fn resolves_cache_ttls_per_region_with_defaults() {
        let (mut state, server) = state_with_router().await;
        let config: Config = serde_yaml::from_str(
            "backend: {}\nservers:\n  cn:\n    cache_ttls:\n      ranking_top100: 0.5\n      max_stale: 60\n",
        )
        .unwrap();
        Arc::get_mut(&mut state).unwrap().config = config;

        // Configured region: overridden fields apply (fractional seconds are
        // how a 1s poller gets distinct data every poll), the rest default.
        let cn = cache_ttls(&state, "cn");
        assert_eq!(cn.ranking_top100, 0.5);
        assert_eq!(cn.max_stale, 60.0);
        assert_eq!(cn.ranking_border, 30.0);
        assert_eq!(cn.static_endpoints, 300.0);
        assert_eq!((cn.profile, cn.housing_list), (5.0, 5.0));

        // Unconfigured region and unparsable server both fall back to defaults.
        for server in ["jp", "bogus"] {
            let ttls = cache_ttls(&state, server);
            assert_eq!(ttls.ranking_top100, 1.0);
            assert_eq!(ttls.ranking_border, 30.0);
            assert_eq!(ttls.static_endpoints, 300.0);
            assert_eq!(ttls.max_stale, 30.0);
        }
        server.abort();
    }

    #[test]
    fn parses_booleans_encodes_paths_and_serializes_api_response() {
        assert!(parse_optional_bool(None, "flag", true).unwrap());
        assert!(!parse_optional_bool(Some(""), "flag", false).unwrap());
        assert!(parse_optional_bool(Some("TRUE"), "flag", false).unwrap());
        assert!(!parse_optional_bool(Some("false"), "flag", true).unwrap());
        assert!(parse_optional_bool(Some("yes"), "flag", false).is_err());
        assert_eq!(encode_path_segment("a b/中-._~"), "a%20b%2F%E4%B8%AD-._~");

        let response = ApiResponse {
            status: StatusCode::CREATED,
            body: json!({"ok": true}),
        }
        .into_response();
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn validates_router_and_endpoint_identifiers() {
        let (state, server) = state_with_router().await;
        assert!(matches!(
            get_router(&state, "bad"),
            Err(AppError::InvalidServerRegion(_))
        ));
        assert!(matches!(
            get_router(&state, "tw"),
            Err(AppError::NoClientAvailable)
        ));

        assert!(get_user_profile(
            State(state.clone()),
            axum::Extension(None),
            Path(("jp".to_string(), "abc".to_string())),
            Query(CacheQuery::default())
        )
        .await
        .is_err());
        assert!(get_mysekai_housing_competition_list(
            State(state.clone()),
            Path(("jp".to_string(), "x".to_string())),
            Query(MySekaiHousingCompetitionListQuery {
                is_lottery: None,
                cache: None,
            })
        )
        .await
        .is_err());
        assert!(post_mysekai_housing_competition_entry(
            State(state.clone()),
            Path(("jp".to_string(), "x".to_string(), "2".to_string())),
            Query(MySekaiHousingCompetitionEntryQuery {
                is_back_number: None,
                mysekai_owner_user_submitted_at: 1,
            })
        )
        .await
        .is_err());
        assert!(post_mysekai_housing_competition_entry(
            State(state.clone()),
            Path(("jp".to_string(), "1".to_string(), "x".to_string())),
            Query(MySekaiHousingCompetitionEntryQuery {
                is_back_number: None,
                mysekai_owner_user_submitted_at: 1,
            })
        )
        .await
        .is_err());
        assert!(get_mysekai_housing_competition_back_number_list(
            State(state.clone()),
            Path(("jp".to_string(), "x".to_string()))
        )
        .await
        .is_err());
        assert!(get_event_ranking_top100(
            State(state.clone()),
            Path(("jp".to_string(), "x".to_string())),
            Query(CacheQuery::default())
        )
        .await
        .is_err());
        assert!(get_event_ranking_border(
            State(state.clone()),
            Path(("jp".to_string(), "x".to_string())),
            Query(CacheQuery::default())
        )
        .await
        .is_err());
        // The cache switch is a boolean; anything else is the caller's mistake.
        let bad = || CacheQuery {
            cache: Some("maybe".to_string()),
        };
        assert!(matches!(
            get_system(State(state.clone()), Path("jp".to_string()), Query(bad())).await,
            Err(AppError::ParseError(_))
        ));
        assert!(matches!(
            get_user_profile(
                State(state.clone()),
                axum::Extension(None),
                Path(("jp".to_string(), "1".to_string())),
                Query(bad())
            )
            .await,
            Err(AppError::ParseError(_))
        ));
        assert!(matches!(
            get_mysekai_housing_competition_list(
                State(state.clone()),
                Path(("jp".to_string(), "1".to_string())),
                Query(MySekaiHousingCompetitionListQuery {
                    is_lottery: None,
                    cache: Some("maybe".to_string()),
                })
            )
            .await,
            Err(AppError::ParseError(_))
        ));

        for (user, score) in [("bad", "score"), ("1", ""), ("1", "."), ("1", "..")] {
            assert!(get_custom_music_score_published_search(
                State(state.clone()),
                Path(("jp".to_string(), user.to_string(), score.to_string()))
            )
            .await
            .is_err());
        }
        server.abort();
    }

    #[tokio::test]
    async fn proxies_all_get_and_post_handlers() {
        let (state, server) = state_with_router().await;
        let auth = crate::api::middleware::AuthUser {
            id: "caller".to_string(),
            credential: "credential".to_string(),
        };
        let profile = get_user_profile(
            State(state.clone()),
            axum::Extension(Some(auth)),
            Path(("jp".to_string(), "123".to_string())),
            Query(CacheQuery::default()),
        )
        .await
        .unwrap();
        assert_eq!(body_json(profile).await["proxied"], true);

        let list = get_mysekai_housing_competition_list(
            State(state.clone()),
            Path(("jp".to_string(), "1".to_string())),
            Query(MySekaiHousingCompetitionListQuery {
                is_lottery: Some("false".to_string()),
                cache: Some("false".to_string()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(list.status(), StatusCode::OK);
        assert_eq!(body_json(list).await["proxied"], true);
        let entry = post_mysekai_housing_competition_entry(
            State(state.clone()),
            Path(("jp".to_string(), "1".to_string(), "2".to_string())),
            Query(MySekaiHousingCompetitionEntryQuery {
                is_back_number: Some("true".to_string()),
                mysekai_owner_user_submitted_at: 10,
            }),
        )
        .await
        .unwrap();
        assert_eq!(entry.body["proxied"], true);

        assert!(get_mysekai_housing_competition_back_number_top_list(
            State(state.clone()),
            Path("jp".to_string())
        )
        .await
        .is_ok());
        assert!(get_mysekai_housing_competition_back_number_list(
            State(state.clone()),
            Path(("jp".to_string(), "7".to_string()))
        )
        .await
        .is_ok());
        for user in ["%user_id", "%25user_id", "{userId}", "123"] {
            assert!(get_custom_music_score_published_search(
                State(state.clone()),
                Path(("jp".to_string(), user.to_string(), "score / id".to_string()))
            )
            .await
            .is_ok());
        }

        for response in [
            get_system(
                State(state.clone()),
                Path("jp".to_string()),
                Query(CacheQuery::default()),
            )
            .await
            .unwrap(),
            get_information(
                State(state.clone()),
                Path("jp".to_string()),
                Query(no_cache()),
            )
            .await
            .unwrap(),
            get_event_ranking_top100(
                State(state.clone()),
                Path(("jp".to_string(), "1".to_string())),
                Query(CacheQuery::default()),
            )
            .await
            .unwrap(),
            get_event_ranking_border(
                State(state.clone()),
                Path(("jp".to_string(), "1".to_string())),
                Query(no_cache()),
            )
            .await
            .unwrap(),
        ] {
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<JsonValue>(&body).unwrap()["proxied"],
                true
            );
        }
        server.abort();
    }

    // The response cache key has no account in it (paths keep the literal
    // `{userId}` and the caller is not part of it), so only answers that do
    // not depend on the calling or the bot account may be cached. The
    // endpoints whose answers do (housing entry, back-number lists, custom
    // score search) must reach the game on every call and never touch Redis.
    #[tokio::test]
    async fn only_account_independent_answers_are_cached() {
        let (state, store, requests) = counting_state("backend: {}").await;
        let caller = || {
            Some(crate::api::middleware::AuthUser {
                id: "caller-42".to_string(),
                credential: "credential".to_string(),
            })
        };
        for round in 1..=2 {
            let before = requests.lock().len();
            post_mysekai_housing_competition_entry(
                State(state.clone()),
                Path(("jp".to_string(), "1".to_string(), "2".to_string())),
                Query(MySekaiHousingCompetitionEntryQuery {
                    is_back_number: None,
                    mysekai_owner_user_submitted_at: 10,
                }),
            )
            .await
            .unwrap();
            get_mysekai_housing_competition_back_number_top_list(
                State(state.clone()),
                Path("jp".to_string()),
            )
            .await
            .unwrap();
            get_mysekai_housing_competition_back_number_list(
                State(state.clone()),
                Path(("jp".to_string(), "7".to_string())),
            )
            .await
            .unwrap();
            get_custom_music_score_published_search(
                State(state.clone()),
                Path(("jp".to_string(), "%user_id".to_string(), "s".to_string())),
            )
            .await
            .unwrap();
            assert_eq!(requests.lock().len() - before, 4, "round {round}");
        }
        assert!(store.lock().is_empty(), "uncached endpoints wrote to Redis");

        // Every cached endpoint, called with an authenticated caller.
        get_user_profile(
            State(state.clone()),
            axum::Extension(caller()),
            Path(("jp".to_string(), "123".to_string())),
            Query(CacheQuery::default()),
        )
        .await
        .unwrap();
        let region = || Path("jp".to_string());
        let event = || Path(("jp".to_string(), "9".to_string()));
        let query = || Query(CacheQuery::default());
        get_system(State(state.clone()), region(), query())
            .await
            .unwrap();
        get_information(State(state.clone()), region(), query())
            .await
            .unwrap();
        get_event_ranking_top100(State(state.clone()), event(), query())
            .await
            .unwrap();
        get_event_ranking_border(State(state.clone()), event(), query())
            .await
            .unwrap();
        get_mysekai_housing_competition_list(
            State(state.clone()),
            Path(("jp".to_string(), "3".to_string())),
            Query(MySekaiHousingCompetitionListQuery {
                is_lottery: Some("false".to_string()),
                cache: None,
            }),
        )
        .await
        .unwrap();
        let mut keys: Vec<String> = store.lock().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "haruki_sekai_resp:jp:/event/9/ranking-border",
                "haruki_sekai_resp:jp:/information",
                "haruki_sekai_resp:jp:/system",
                "haruki_sekai_resp:jp:/user/{userId}/123/profile",
                "haruki_sekai_resp:jp:/user/{userId}/event/9/ranking?rankingViewType=top100",
                "haruki_sekai_resp:jp:/user/{userId}/mysekai/housing-competition/3/list?isLottery=False",
            ]
        );
    }
}
