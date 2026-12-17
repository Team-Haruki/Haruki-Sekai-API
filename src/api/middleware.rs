//! The auth layer of the authenticated public routes: hands the request's
//! headers to [`crate::auth::Auth`] (`AppState::auth`) and answers a refusal
//! with the API's error body.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};

/// The request extension the handlers read (`crate::auth::AuthUser`).
pub use crate::auth::AuthUser;
use crate::error::ApiErrorResponse;
use crate::AppState;

pub async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    req.extensions_mut().insert(None::<AuthUser>);
    // Open mode is INTENTIONAL: a deployment that enables no scheme runs
    // without authentication, and every endpoint is deliberately public
    // (`Auth::authorize` answers `Ok(None)`). Do not "fix" this to fail
    // closed: auth is opted into via configuration (`docs/auth.md`).
    match state.auth.authorize(req.headers(), req.uri().path()).await {
        Ok(Some(user)) => {
            req.extensions_mut().insert(Some(user));
        }
        Ok(None) => {}
        Err((status, message)) => return error_response(status, &message),
    }
    next.run(req).await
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

    use super::*;

    #[tokio::test]
    async fn error_response_has_matching_status_and_json_body() {
        let response = error_response(StatusCode::FORBIDDEN, "denied");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = sonic_rs::from_slice(&body).unwrap();
        assert_eq!(json["status"], 403);
        assert_eq!(json["message"], "denied");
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
            let db = crate::test_support::auth_db().await;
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
            (with_legacy_auth(state).await, hits)
        }

        /// `state.auth` as `main` builds it from a file without an `auth`
        /// section: `database.enabled` (here: a users DB is given) and the
        /// signing key, resolved by `Config::auth_settings`. Call again after
        /// changing `state.redis`.
        async fn with_legacy_auth(mut state: AppState) -> AppState {
            state.config.database.enabled = state.db.is_some();
            state.config.database.dsn = "sqlite::memory:".to_string();
            state.config.backend.sekai_user_jwt_signing_key =
                state.jwt_secret.clone().unwrap_or_default();
            let settings = state.config.auth_settings().unwrap();
            assert!(settings.simple_jwt_derived);
            state.auth = Arc::new(
                crate::auth::Auth::from_settings(&settings, state.db.as_ref(), &state.redis)
                    .await
                    .unwrap(),
            );
            state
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

        // An `AppState` whose `auth` is a default (as a library user may
        // write) refuses every authenticated route: never open mode.
        #[tokio::test]
        async fn a_default_auth_refuses_every_authenticated_route() {
            let (mut state, hits) = state(Some(users_db(&["jp"]).await), Some(SECRET)).await;
            state.auth = Default::default();
            let state = Arc::new(state);
            for (method, path) in AUTHED {
                for token in [None, Some(user_token())] {
                    let (status, body) = call(&state, method, path, token.as_deref()).await;
                    assert_eq!(
                        (status, body),
                        (StatusCode::UNAUTHORIZED, failed(401, "Missing token")),
                        "{method} {path}"
                    );
                }
            }
            assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing reached the game");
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
            // `exp` is validated only when present (owner decision,
            // 2026-12-17): a future one passes, a past one is refused, and
            // a token without one (all tokens issued so far) never expires.
            let now = jsonwebtoken::get_current_timestamp();
            let with_exp = |exp: u64| {
                token(
                    serde_json::json!({"uid": "user", "credential": "credential", "exp": exp}),
                    SECRET,
                )
            };
            let (status, _) =
                call(&state, "GET", "/api/jp/system", Some(&with_exp(now + 600))).await;
            assert_eq!(status, StatusCode::OK, "exp in the future");
            assert_eq!(hits.load(Ordering::SeqCst), 3);
            let (status, body) = call(&state, "GET", "/api/jp/system", Some(&with_exp(1))).await;
            assert_eq!(
                (status, body),
                (
                    StatusCode::UNAUTHORIZED,
                    failed(401, "Invalid token: ExpiredSignature")
                )
            );
            assert_eq!(
                hits.load(Ordering::SeqCst),
                3,
                "an expired token reaches nothing"
            );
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
            let state = Arc::new(with_legacy_auth(state).await);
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
                let state = Arc::new(with_legacy_auth(state).await);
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
