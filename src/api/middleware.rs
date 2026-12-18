use std::sync::Arc;

use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};

use crate::db::entity::{sekai_user, sekai_user_server};
use crate::error::ApiErrorResponse;
use crate::AppState;

/// Auth cache TTL. Deliberately short: revocation by deleting the user or the
/// per-server grant row does not rotate the credential (which is part of the
/// cache key), so this TTL bounds how long a revoked user keeps access.
const AUTH_CACHE_TTL_SECS: u64 = 300;
type AuthFailure = (StatusCode, String);

#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub uid: String,
    pub credential: String,
    #[serde(default)]
    pub exp: Option<usize>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct AuthUser {
    pub id: String,
    pub credential: String,
}

pub async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    req.extensions_mut().insert(None::<AuthUser>);
    // Open mode is INTENTIONAL: a deployment that does not enable the user
    // database (or does not configure a JWT signing key) runs without
    // authentication, and every endpoint is deliberately public. Do not "fix"
    // this to fail closed — auth is opted into via configuration.
    let Some(ref db) = state.db else {
        return next.run(req).await;
    };
    let jwt_secret = match &state.jwt_secret {
        Some(s) if !s.is_empty() => s,
        _ => return next.run(req).await,
    };
    let token = match extract_token(req.headers()) {
        Ok(token) => token,
        Err((status, message)) => return error_response(status, &message),
    };
    let claims = match decode_claims(&token, jwt_secret) {
        Ok(claims) => claims,
        Err((status, message)) => return error_response(status, &message),
    };
    if claims.uid.is_empty() || claims.credential.is_empty() {
        return error_response(StatusCode::UNAUTHORIZED, "Invalid token payload");
    }
    let path = req.uri().path();
    tracing::debug!("Extracting server from path: {}", path);
    let server = extract_server_from_path(path);
    tracing::debug!("Extracted server: {}", server);
    if authorization_is_cached(state.redis.get(), &claims, &server).await {
        insert_auth_user(&mut req, &claims);
        return next.run(req).await;
    }
    let user = match authorize_user(db, &claims, &server).await {
        Ok(user) => user,
        Err((status, message)) => return error_response(status, &message),
    };
    cache_authorization(state.redis.get(), &user, &server).await;
    req.extensions_mut().insert(Some(user));
    next.run(req).await
}

fn extract_token(headers: &axum::http::HeaderMap) -> Result<String, AuthFailure> {
    let header = headers
        .get("x-haruki-sekai-token")
        .ok_or_else(|| auth_failure(StatusCode::UNAUTHORIZED, "Missing token"))?;
    header
        .to_str()
        .map(str::to_owned)
        .map_err(|_| auth_failure(StatusCode::UNAUTHORIZED, "Invalid token header"))
}

fn decode_claims(token: &str, jwt_secret: &str) -> Result<Claims, AuthFailure> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.required_spec_claims.clear();
    validation.validate_exp = false;
    decode::<Claims>(
        &token,
        &DecodingKey::from_secret(jwt_secret.as_bytes()),
        &validation,
    )
    .map(|data| data.claims)
    .map_err(|e| {
        tracing::warn!("JWT decode failed: {:?}", e);
        auth_failure(StatusCode::UNAUTHORIZED, format!("Invalid token: {}", e))
    })
}

fn auth_failure(status: StatusCode, message: impl Into<String>) -> AuthFailure {
    (status, message.into())
}

fn cache_key(user_id: &str, server: &str, credential: &str) -> String {
    format!("haruki_sekai_api:{user_id}:{server}:{credential}")
}

async fn authorization_is_cached(
    redis: Option<&redis::aio::ConnectionManager>,
    claims: &Claims,
    server: &str,
) -> bool {
    let Some(redis) = redis else {
        return false;
    };
    let mut conn = redis.clone();
    let key = cache_key(&claims.uid, server, &claims.credential);
    redis::AsyncCommands::get::<_, Option<String>>(&mut conn, key)
        .await
        .ok()
        .flatten()
        .is_some()
}

fn insert_auth_user(req: &mut Request<Body>, claims: &Claims) {
    req.extensions_mut().insert(Some(AuthUser {
        id: claims.uid.clone(),
        credential: claims.credential.clone(),
    }));
}

async fn authorize_user(
    db: &DatabaseConnection,
    claims: &Claims,
    server: &str,
) -> Result<AuthUser, AuthFailure> {
    tracing::debug!("Checking user {} for server {}", claims.uid, server);
    let user = sekai_user::Entity::find_by_id(&claims.uid)
        .one(db)
        .await
        .map_err(|e| {
            tracing::error!("Database error looking up user: {:?}", e);
            auth_failure(StatusCode::INTERNAL_SERVER_ERROR, "Database error")
        })?
        .ok_or_else(|| {
            tracing::warn!("User {} not found in database", claims.uid);
            auth_failure(StatusCode::UNAUTHORIZED, "User not found")
        })?;
    if user.credential != claims.credential {
        return Err(auth_failure(StatusCode::UNAUTHORIZED, "Invalid credential"));
    }
    tracing::debug!(
        "Checking server authorization: user={}, server={}",
        user.id,
        server
    );
    let authorized = sekai_user_server::Entity::find()
        .filter(sekai_user_server::Column::UserId.eq(&user.id))
        .filter(sekai_user_server::Column::Server.eq(server))
        .one(db)
        .await
        .map_err(|e| {
            tracing::error!("Database error checking server auth: {:?}", e);
            auth_failure(StatusCode::INTERNAL_SERVER_ERROR, "Database error")
        })?
        .is_some();
    if !authorized {
        tracing::warn!("User {} not authorized for server {}", user.id, server);
        return Err(auth_failure(
            StatusCode::FORBIDDEN,
            "Not authorized for this server",
        ));
    }
    tracing::debug!("User {} authorized for server {}", user.id, server);
    Ok(AuthUser {
        id: claims.uid.clone(),
        credential: claims.credential.clone(),
    })
}

async fn cache_authorization(
    redis: Option<&redis::aio::ConnectionManager>,
    user: &AuthUser,
    server: &str,
) {
    let Some(redis) = redis else {
        return;
    };
    let mut conn = redis.clone();
    let key = cache_key(&user.id, server, &user.credential);
    let _: Result<(), _> =
        redis::AsyncCommands::set_ex(&mut conn, key, "1", AUTH_CACHE_TTL_SECS).await;
}

fn extract_server_from_path(path: &str) -> String {
    let mut parts = path.split('/').filter(|s| !s.is_empty());
    let first = match parts.next() {
        Some(part) => part,
        None => return String::new(),
    };
    let server = if first.eq_ignore_ascii_case("api") || first.eq_ignore_ascii_case("image") {
        parts.next().unwrap_or_default()
    } else {
        first
    };
    server.to_ascii_lowercase()
}

fn error_response(status: StatusCode, message: &str) -> Response {
    let body = ApiErrorResponse {
        result: "failed",
        status: status.as_u16(),
        message: message.to_string(),
    };
    match sonic_rs::to_string(&body) {
        Ok(json) => (status, [("content-type", "application/json")], json).into_response(),
        // Keep the HTTP status consistent with the fallback body's status.
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [("content-type", "application/json")],
            r#"{"result":"failed","status":500,"message":"Internal error"}"#.to_string(),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use axum::http::{HeaderMap, HeaderValue};
    use jsonwebtoken::{encode, EncodingKey, Header};
    use sea_orm::{ConnectionTrait, Database};

    use super::*;

    #[test]
    fn extract_server_uses_segment_after_api_prefix() {
        assert_eq!(extract_server_from_path("/api/jp/system"), "jp");
    }

    #[test]
    fn extract_server_falls_back_to_first_segment_without_api_prefix() {
        assert_eq!(extract_server_from_path("/jp/system"), "jp");
    }

    #[test]
    fn extract_server_handles_empty_or_incomplete_paths() {
        assert_eq!(extract_server_from_path("/"), "");
        assert_eq!(extract_server_from_path("/api"), "");
    }

    #[test]
    fn extract_server_uses_segment_after_image_prefix() {
        assert_eq!(extract_server_from_path("/image/tw/mysekai/1/2"), "tw");
    }

    #[test]
    fn token_header_is_required_and_must_be_text() {
        let headers = HeaderMap::new();
        assert_eq!(
            extract_token(&headers).unwrap_err(),
            (StatusCode::UNAUTHORIZED, "Missing token".to_string())
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-haruki-sekai-token",
            HeaderValue::from_bytes(&[0xff]).unwrap(),
        );
        assert_eq!(
            extract_token(&headers).unwrap_err(),
            (StatusCode::UNAUTHORIZED, "Invalid token header".to_string())
        );

        headers.insert(
            "x-haruki-sekai-token",
            HeaderValue::from_static("signed-token"),
        );
        assert_eq!(extract_token(&headers).unwrap(), "signed-token");
    }

    #[test]
    fn claims_decode_with_matching_secret_and_reject_wrong_secret() {
        let claims = Claims {
            uid: "user".to_string(),
            credential: "credential".to_string(),
            exp: None,
        };
        let token = encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(b"correct-secret"),
        )
        .unwrap();

        let decoded = decode_claims(&token, "correct-secret").unwrap();
        assert_eq!(decoded.uid, "user");
        assert_eq!(decoded.credential, "credential");
        let failure = decode_claims(&token, "wrong-secret").unwrap_err();
        assert_eq!(failure.0, StatusCode::UNAUTHORIZED);
        assert!(failure.1.starts_with("Invalid token:"));
    }

    #[tokio::test]
    async fn no_redis_cache_is_a_clean_miss_and_noop_write() {
        let claims = Claims {
            uid: "user".to_string(),
            credential: "credential".to_string(),
            exp: None,
        };
        assert!(!authorization_is_cached(None, &claims, "jp").await);
        let user = AuthUser {
            id: claims.uid.clone(),
            credential: claims.credential.clone(),
        };
        cache_authorization(None, &user, "jp").await;
        assert_eq!(
            cache_key(&user.id, "jp", &user.credential),
            "haruki_sekai_api:user:jp:credential"
        );
    }

    #[test]
    fn inserts_authenticated_user_into_request_extensions() {
        let claims = Claims {
            uid: "user".to_string(),
            credential: "credential".to_string(),
            exp: None,
        };
        let mut request = Request::new(Body::empty());
        insert_auth_user(&mut request, &claims);

        let user = request
            .extensions()
            .get::<Option<AuthUser>>()
            .and_then(Option::as_ref)
            .unwrap();
        assert_eq!(user.id, "user");
        assert_eq!(user.credential, "credential");
    }

    #[tokio::test]
    async fn error_response_has_matching_status_and_json_body() {
        let response = error_response(StatusCode::FORBIDDEN, "denied");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = sonic_rs::from_slice(&body).unwrap();
        assert_eq!(json["status"], 403);
        assert_eq!(json["message"], "denied");
    }

    async fn auth_db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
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

    #[tokio::test]
    async fn database_authorization_checks_user_credential_and_server_grant() {
        let db = auth_db().await;
        let claims = Claims {
            uid: "user".to_string(),
            credential: "credential".to_string(),
            exp: None,
        };
        let missing = authorize_user(&db, &claims, "jp").await.unwrap_err();
        assert_eq!(missing.0, StatusCode::UNAUTHORIZED);

        db.execute_unprepared(
            "INSERT INTO sekai_users (id, credential, remark) VALUES ('user', 'credential', '')",
        )
        .await
        .unwrap();
        let mut wrong = Claims {
            uid: claims.uid.clone(),
            credential: "wrong".to_string(),
            exp: None,
        };
        assert_eq!(
            authorize_user(&db, &wrong, "jp").await.unwrap_err().0,
            StatusCode::UNAUTHORIZED
        );
        wrong.credential = claims.credential.clone();
        assert_eq!(
            authorize_user(&db, &wrong, "jp").await.unwrap_err().0,
            StatusCode::FORBIDDEN
        );

        db.execute_unprepared(
            "INSERT INTO sekai_user_servers (user_id, server) VALUES ('user', 'jp')",
        )
        .await
        .unwrap();
        let user = authorize_user(&db, &claims, "jp").await.unwrap();
        assert_eq!(user.id, "user");
        assert_eq!(user.credential, "credential");
    }

    #[tokio::test]
    async fn database_authorization_maps_query_failures_to_server_error() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let claims = Claims {
            uid: "user".to_string(),
            credential: "credential".to_string(),
            exp: None,
        };
        assert_eq!(
            authorize_user(&db, &claims, "jp").await.unwrap_err().0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    // ------------------------------------------------------------------
    // Router-level behaviour: the middleware as `create_router` mounts it.
    // These pin today's contract (status codes, error bodies, open mode,
    // cache semantics) before the auth layer is reworked.

    mod via_router {
        use std::sync::atomic::Ordering;
        use std::sync::Arc;

        use axum::body::{to_bytes, Body};
        use axum::http::{Request, StatusCode};
        use jsonwebtoken::{encode, EncodingKey, Header};
        use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection};
        use tower::ServiceExt;

        use crate::config::ServerRegion;
        use crate::test_support::{app_state, fake_peer, fake_redis, remote_router};
        use crate::AppState;

        const SECRET: &str = "signing-key";

        fn token(claims: serde_json::Value, secret: &str) -> String {
            encode(
                &Header::default(),
                &claims,
                &EncodingKey::from_secret(secret.as_bytes()),
            )
            .unwrap()
        }

        fn user_token() -> String {
            token(
                serde_json::json!({"uid": "user", "credential": "credential"}),
                SECRET,
            )
        }

        /// Users DB with `user`/`credential` granted `servers`.
        async fn users_db(servers: &[&str]) -> DatabaseConnection {
            let db = super::auth_db().await;
            db.execute_unprepared(
                "INSERT INTO sekai_users (id, credential, remark) VALUES ('user', 'credential', '')",
            )
            .await
            .unwrap();
            for server in servers {
                db.execute_unprepared(&format!(
                    "INSERT INTO sekai_user_servers (user_id, server) VALUES ('user', '{server}')"
                ))
                .await
                .unwrap();
            }
            db
        }

        /// A state whose `jp` router reaches a fake peer answering
        /// `{"served":true}`, so a request that passes auth answers 200.
        async fn state(
            db: Option<DatabaseConnection>,
            secret: Option<&str>,
        ) -> (AppState, Arc<std::sync::atomic::AtomicUsize>) {
            let (url, hits) = fake_peer(serde_json::json!({"served": true})).await;
            let mut state = app_state("backend: {}");
            state
                .routers
                .insert(ServerRegion::Jp, remote_router(ServerRegion::Jp, &url));
            state.db = db;
            state.jwt_secret = secret.map(str::to_string);
            (state, hits)
        }

        async fn call(
            state: &Arc<AppState>,
            method: &str,
            path: &str,
            token: Option<&str>,
        ) -> (StatusCode, String) {
            let mut request = Request::builder().method(method).uri(path);
            if let Some(token) = token {
                request = request.header("x-haruki-sekai-token", token);
            }
            let response = crate::api::routes::create_router(state.clone())
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        }

        fn failed(status: u16, message: &str) -> String {
            format!(r#"{{"result":"failed","status":{status},"message":"{message}"}}"#)
        }

        // Every authenticated route: the nine `/api` reads and writes plus the
        // mysekai image route (its Nuverse branch drives a game call with the
        // shared bot account).
        const AUTHED: &[(&str, &str)] = &[
            ("GET", "/api/jp/1/profile"),
            ("GET", "/api/jp/system"),
            ("GET", "/api/jp/information"),
            ("GET", "/api/jp/user/mysekai/housing-competition/1/list"),
            (
                "POST",
                "/api/jp/user/mysekai/housing-competition/1/mysekai-owner/2/entry?mysekaiOwnerUserSubmittedAt=1",
            ),
            ("GET", "/api/jp/mysekai/housing-competition/back-number-top-list"),
            ("GET", "/api/jp/mysekai/housing-competition/1/back-number-list"),
            ("GET", "/api/jp/user/1/custom-music-score/published/search/x"),
            ("GET", "/api/jp/event/1/ranking-top100"),
            ("GET", "/api/jp/event/1/ranking-border"),
            ("GET", "/image/jp/mysekai/1/2"),
        ];

        #[tokio::test]
        async fn every_api_route_and_the_mysekai_image_require_a_token() {
            let (state, hits) = state(Some(users_db(&["jp"]).await), Some(SECRET)).await;
            let state = Arc::new(state);
            for (method, path) in AUTHED {
                let (status, body) = call(&state, method, path, None).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
                assert_eq!(body, failed(401, "Missing token"), "{method} {path}");
            }
            assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing reached the game");
            // The public routes stay public: health, the hash-addressed CP
            // image routes and the node-to-node endpoints (their own token).
            for path in [
                "/health",
                "/image/jp/custom-profile-card/thumbnail/a/b",
                "/image/jp/mysekai-housing/a/b",
                "/image/jp/blob/custom-music-score/full/a/b",
                "/internal/egress",
            ] {
                let (status, _) = call(&state, "GET", path, None).await;
                assert_ne!(status, StatusCode::UNAUTHORIZED, "{path}");
            }
        }

        #[tokio::test]
        async fn a_valid_token_with_a_grant_reaches_the_handler() {
            let (state, hits) = state(Some(users_db(&["jp"]).await), Some(SECRET)).await;
            let state = Arc::new(state);
            let (status, body) = call(&state, "GET", "/api/jp/system", Some(&user_token())).await;
            assert_eq!(
                (status, body.as_str()),
                (StatusCode::OK, r#"{"served":true}"#)
            );
            // The server segment is matched case-insensitively against grants.
            let (status, _) = call(&state, "GET", "/api/JP/system", Some(&user_token())).await;
            assert_eq!(status, StatusCode::OK);
            // `exp` is not validated today: an expired token still passes.
            let expired = token(
                serde_json::json!({"uid": "user", "credential": "credential", "exp": 1}),
                SECRET,
            );
            let (status, _) = call(&state, "GET", "/api/jp/system", Some(&expired)).await;
            assert_eq!(status, StatusCode::OK, "exp is ignored");
            assert_eq!(hits.load(Ordering::SeqCst), 3);
        }

        #[tokio::test]
        async fn rejections_have_fixed_statuses_and_bodies() {
            let (state, hits) = state(Some(users_db(&["jp"]).await), Some(SECRET)).await;
            let state = Arc::new(state);
            let cases = [
                // Granted jp only.
                (
                    "/api/en/system",
                    Some(user_token()),
                    403,
                    Some("Not authorized for this server"),
                ),
                (
                    "/api/jp/system",
                    Some(token(
                        serde_json::json!({"uid": "user", "credential": "other"}),
                        SECRET,
                    )),
                    401,
                    Some("Invalid credential"),
                ),
                (
                    "/api/jp/system",
                    Some(token(
                        serde_json::json!({"uid": "nobody", "credential": "credential"}),
                        SECRET,
                    )),
                    401,
                    Some("User not found"),
                ),
                (
                    "/api/jp/system",
                    Some(token(
                        serde_json::json!({"uid": "", "credential": "credential"}),
                        SECRET,
                    )),
                    401,
                    Some("Invalid token payload"),
                ),
                // Signed with another key: the message carries the decoder's reason.
                (
                    "/api/jp/system",
                    Some(token(
                        serde_json::json!({"uid": "user", "credential": "credential"}),
                        "another-key",
                    )),
                    401,
                    None,
                ),
                ("/api/jp/system", Some("not-a-jwt".to_string()), 401, None),
            ];
            for (path, token, status, message) in cases {
                let (got, body) = call(&state, "GET", path, token.as_deref()).await;
                assert_eq!(got.as_u16(), status, "{path} {token:?}");
                match message {
                    Some(message) => assert_eq!(body, failed(status, message)),
                    None => {
                        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(json["result"], "failed");
                        assert_eq!(json["status"], 401);
                        assert!(json["message"]
                            .as_str()
                            .unwrap()
                            .starts_with("Invalid token: "));
                    }
                }
            }
            assert_eq!(hits.load(Ordering::SeqCst), 0);
        }

        // Open mode is intentional: without a users DB, or with an empty or
        // absent signing key, every route is public and a token is ignored.
        #[tokio::test]
        async fn open_mode_without_users_db_or_signing_key() {
            for (db, secret) in [
                (None, Some(SECRET)),
                (Some(users_db(&[]).await), None),
                (Some(users_db(&[]).await), Some("")),
                (None, None),
            ] {
                let (state, _) = state(db, secret).await;
                let state = Arc::new(state);
                let (status, body) = call(&state, "GET", "/api/jp/system", None).await;
                assert_eq!(
                    (status, body.as_str()),
                    (StatusCode::OK, r#"{"served":true}"#)
                );
                let (status, _) =
                    call(&state, "GET", "/api/jp/system", Some("garbage-token")).await;
                assert_eq!(status, StatusCode::OK, "a token is not even decoded");
            }
        }

        // A successful check is cached in Redis for 300 s under
        // uid:server:credential; a hit skips the users DB entirely, which is
        // why revocation takes up to the TTL.
        #[tokio::test]
        async fn authorization_is_cached_in_redis_for_the_ttl() {
            let redis = fake_redis().await;
            let db = users_db(&["jp"]).await;
            let (mut state, _) = state(Some(db.clone()), Some(SECRET)).await;
            state.redis = crate::db::RedisSlot::connected(redis.manager.clone());
            let state = Arc::new(state);
            let token = user_token();
            let (status, _) = call(&state, "GET", "/api/jp/system", Some(&token)).await;
            assert_eq!(status, StatusCode::OK);
            let key = "haruki_sekai_api:user:jp:credential";
            let auth_commands = || {
                redis
                    .commands
                    .lock()
                    .iter()
                    .filter(|args| args[1].starts_with("haruki_sekai_api:"))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                auth_commands(),
                vec![
                    vec!["GET".to_string(), key.to_string()],
                    vec![
                        "SETEX".to_string(),
                        key.to_string(),
                        "300".to_string(),
                        "1".to_string()
                    ],
                ]
            );
            // Revoke in the DB: the cached grant still answers.
            db.execute_unprepared("DELETE FROM sekai_user_servers")
                .await
                .unwrap();
            let (status, _) = call(&state, "GET", "/api/jp/system", Some(&token)).await;
            assert_eq!(status, StatusCode::OK, "served from the cache");
            // Another server is another key: the DB is asked and says no.
            let (status, _) = call(&state, "GET", "/api/en/system", Some(&token)).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            // A failing Redis reads as a miss; the DB decides (now revoked).
            redis.failing.store(true, Ordering::SeqCst);
            let (status, _) = call(&state, "GET", "/api/jp/system", Some(&token)).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            // A failed check is never cached.
            let auth_keys = redis
                .store
                .lock()
                .keys()
                .filter(|key| key.starts_with("haruki_sekai_api:"))
                .count();
            assert_eq!(auth_keys, 1);
        }

        // A users DB that is configured but cannot answer fails closed with a
        // 500, except for grants still cached in Redis.
        #[tokio::test]
        async fn an_unreachable_users_db_fails_closed() {
            let mut options = ConnectOptions::new("postgres://user:pass@127.0.0.1:1/users");
            options
                .connect_lazy(true)
                .acquire_timeout(std::time::Duration::from_millis(300))
                .connect_timeout(std::time::Duration::from_millis(300));
            let unreachable = Database::connect(options).await.unwrap();
            // A reachable database without the auth tables fails the same way.
            let broken = Database::connect("sqlite::memory:").await.unwrap();
            for db in [unreachable, broken] {
                let redis = fake_redis().await;
                let (mut state, hits) = state(Some(db), Some(SECRET)).await;
                state.redis = crate::db::RedisSlot::connected(redis.manager.clone());
                let state = Arc::new(state);
                let (status, body) =
                    call(&state, "GET", "/api/jp/system", Some(&user_token())).await;
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(body, failed(500, "Database error"));
                // Without a token the DB is never asked.
                let (status, _) = call(&state, "GET", "/api/jp/system", None).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED);
                assert_eq!(hits.load(Ordering::SeqCst), 0);
                redis.store.lock().insert(
                    "haruki_sekai_api:user:jp:credential".to_string(),
                    "1".to_string(),
                );
                let (status, _) = call(&state, "GET", "/api/jp/system", Some(&user_token())).await;
                assert_eq!(status, StatusCode::OK, "a cached grant needs no DB");
            }
        }

        // At startup a configured users DB that cannot be reached is fatal:
        // `init_db` (through `db::connect_dependencies`) errors and `main`
        // exits instead of serving in open mode.
        #[tokio::test]
        async fn users_db_init_fails_when_unreachable_or_unset() {
            let missing = std::env::temp_dir()
                .join(format!("haruki_missing_{}", uuid::Uuid::new_v4()))
                .join("users.db");
            for dsn in [
                format!("sqlite://{}?mode=rw", missing.display()),
                String::new(),
            ] {
                let mut config: crate::config::DatabaseConfig =
                    serde_yaml::from_str("enabled: true").unwrap();
                config.dsn = dsn.clone();
                assert!(
                    matches!(
                        crate::db::init_db(&config).await,
                        Err(crate::error::AppError::DatabaseError(_))
                    ),
                    "{dsn}"
                );
            }
        }
    }
}
