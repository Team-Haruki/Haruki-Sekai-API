//! Simple JWT: the `x-haruki-sekai-token` header, an HS256 token signed with
//! `backend.sekai_user_jwt_signing_key` whose `uid` / `credential` must
//! match a row of the users database granted the called server. A granted
//! check is cached in Redis for [`AUTH_CACHE_TTL_SECS`].

use futures::future::BoxFuture;
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};

use super::{auth_failure, AuthFailure, AuthScheme, AuthUser, Authenticator};
use crate::db::entity::{sekai_user, sekai_user_server};
use axum::http::StatusCode;

/// Auth cache TTL. Deliberately short: revocation by deleting the user or the
/// per-server grant row does not rotate the credential (which is part of the
/// cache key), so this TTL bounds how long a revoked user keeps access.
pub const AUTH_CACHE_TTL_SECS: u64 = 300;

/// The header a simple JWT comes in.
pub const HEADER: &str = "x-haruki-sekai-token";

#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub uid: String,
    pub credential: String,
    /// Validated only when present (with `auth.simple_jwt.leeway_secs`,
    /// default 60): a token without `exp` never expires.
    #[serde(default)]
    pub exp: Option<usize>,
}

/// Simple JWT with the users database (fail-closed: a database that cannot
/// answer is a 500, except for grants still cached in Redis).
pub struct SimpleJwtAuthenticator {
    signing_key: String,
    db: DatabaseConnection,
    redis: crate::db::RedisSlot,
    /// Clock-skew allowance of the `exp` check, in seconds.
    leeway_secs: u64,
}

impl SimpleJwtAuthenticator {
    /// An authenticator with the default `exp` leeway
    /// ([`EXP_LEEWAY_SECS`]; see [`Self::with_leeway`]).
    pub fn new(signing_key: String, db: DatabaseConnection, redis: crate::db::RedisSlot) -> Self {
        Self {
            signing_key,
            db,
            redis,
            leeway_secs: EXP_LEEWAY_SECS,
        }
    }

    /// The clock-skew allowance of the `exp` check
    /// (`auth.simple_jwt.leeway_secs`).
    pub fn with_leeway(mut self, leeway: std::time::Duration) -> Self {
        self.leeway_secs = leeway.as_secs();
        self
    }

    async fn authorize(&self, token: &str, server: &str) -> Result<AuthUser, AuthFailure> {
        let claims = decode_claims_with_leeway(token, &self.signing_key, self.leeway_secs)?;
        if claims.uid.is_empty() || claims.credential.is_empty() {
            return Err(auth_failure(
                StatusCode::UNAUTHORIZED,
                "Invalid token payload",
            ));
        }
        if authorization_is_cached(self.redis.get(), &claims, server).await {
            return Ok(AuthUser {
                id: claims.uid,
                credential: claims.credential,
            });
        }
        let user = authorize_user(&self.db, &claims, server).await?;
        cache_authorization(self.redis.get(), &user, server).await;
        Ok(user)
    }
}

impl Authenticator for SimpleJwtAuthenticator {
    fn scheme(&self) -> AuthScheme {
        AuthScheme::SimpleJwt
    }

    fn authenticate<'a>(
        &'a self,
        token: &'a str,
        server: &'a str,
    ) -> BoxFuture<'a, Result<AuthUser, AuthFailure>> {
        Box::pin(self.authorize(token, server))
    }
}

/// Default leeway of the `exp` check, as the decoder's own default
/// (`auth.simple_jwt.leeway_secs`).
pub const EXP_LEEWAY_SECS: u64 = crate::config::DEFAULT_AUTH_LEEWAY_SECS;

/// HS256 with the signing key, decoded exactly as before; then `exp` is
/// checked when the token has one (`"exp": null`, as a serializer of an
/// empty `Option` writes it, counts as none). No other registered claim is
/// required. (`aud` keeps the decoder's default: a token that carries one is
/// refused, as it always was.)
#[cfg(test)]
pub(crate) fn decode_claims(token: &str, jwt_secret: &str) -> Result<Claims, AuthFailure> {
    decode_claims_with_leeway(token, jwt_secret, EXP_LEEWAY_SECS)
}

/// [`decode_claims`] with `leeway_secs` of clock-skew allowance on `exp`.
pub(crate) fn decode_claims_with_leeway(
    token: &str,
    jwt_secret: &str,
    leeway_secs: u64,
) -> Result<Claims, AuthFailure> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.required_spec_claims.clear();
    validation.validate_exp = false;
    let claims = decode::<Claims>(
        token,
        &DecodingKey::from_secret(jwt_secret.as_bytes()),
        &validation,
    )
    .map(|data| data.claims)
    .map_err(|e| {
        tracing::warn!("JWT decode failed: {:?}", e);
        auth_failure(StatusCode::UNAUTHORIZED, format!("Invalid token: {}", e))
    })?;
    if let Some(exp) = claims.exp {
        let now = jsonwebtoken::get_current_timestamp();
        if (exp as u64) < now.saturating_sub(leeway_secs) {
            tracing::warn!("JWT of {} expired at {}", claims.uid, exp);
            return Err(auth_failure(
                StatusCode::UNAUTHORIZED,
                "Invalid token: ExpiredSignature",
            ));
        }
    }
    Ok(claims)
}

pub(crate) fn cache_key(user_id: &str, server: &str, credential: &str) -> String {
    format!("haruki_sekai_api:{user_id}:{server}:{credential}")
}

pub(crate) async fn authorization_is_cached(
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

pub(crate) async fn authorize_user(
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

pub(crate) async fn cache_authorization(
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

#[cfg(test)]
mod tests {
    use jsonwebtoken::{encode, EncodingKey, Header};
    use sea_orm::{ConnectionTrait, Database};

    use super::*;

    fn token(claims: serde_json::Value, secret: &str) -> String {
        encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap()
    }

    fn now() -> u64 {
        jsonwebtoken::get_current_timestamp()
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

    // `exp` is validated only when present: no `exp` never expires, a
    // future one passes, a past one (beyond the 60 s leeway) is refused.
    #[test]
    fn exp_is_validated_only_when_present() {
        let base = serde_json::json!({"uid": "user", "credential": "credential"});
        assert!(decode_claims(&token(base.clone(), "k"), "k").is_ok());
        let with_exp = |exp: u64| {
            let mut claims = base.clone();
            claims["exp"] = exp.into();
            token(claims, "k")
        };
        assert!(decode_claims(&with_exp(now() + 3600), "k").is_ok());
        assert!(
            decode_claims(&with_exp(now() - 30), "k").is_ok(),
            "within the leeway"
        );
        // The leeway is the configured one (`auth.simple_jwt.leeway_secs`).
        assert!(decode_claims_with_leeway(&with_exp(now() - 30), "k", 0).is_err());
        assert!(decode_claims_with_leeway(&with_exp(now() - 90), "k", 120).is_ok());
        let expired = decode_claims(&with_exp(now() - 3600), "k").unwrap_err();
        assert_eq!(
            expired,
            (
                StatusCode::UNAUTHORIZED,
                "Invalid token: ExpiredSignature".to_string()
            )
        );
        assert!(decode_claims(&with_exp(1), "k").is_err());
        // An explicit null is no `exp` (a serialized empty Option).
        let mut null_exp = base.clone();
        null_exp["exp"] = serde_json::Value::Null;
        assert_eq!(decode_claims(&token(null_exp, "k"), "k").unwrap().exp, None);
    }

    // Unchanged: no claim but `uid` / `credential` is required, and an
    // `aud` claim is refused (the decoder's default, as before).
    #[test]
    fn other_registered_claims_keep_their_old_treatment() {
        let nbf_iss = token(
            serde_json::json!({"uid": "u", "credential": "c", "iss": "anyone", "nbf": now() + 3600}),
            "k",
        );
        assert!(decode_claims(&nbf_iss, "k").is_ok());
        let aud = token(
            serde_json::json!({"uid": "u", "credential": "c", "aud": "x"}),
            "k",
        );
        assert_eq!(
            decode_claims(&aud, "k").unwrap_err().1,
            "Invalid token: InvalidAudience"
        );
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

    #[tokio::test]
    async fn database_authorization_checks_user_credential_and_server_grant() {
        let db = crate::test_support::auth_db().await;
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
}
