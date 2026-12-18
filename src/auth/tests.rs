//! Scheme dispatch, Hydra token validation and the JWKS store, against keys
//! generated in the test process and a local stand-in issuer (no network).

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use parking_lot::Mutex;
use sea_orm::ConnectionTrait;

use super::jwks::{parse_key_set, KeySource};
use super::test_keys::{ec_a, jwks, rsa_a, rsa_b};
use super::*;
use crate::config::HydraSettings;

const ISSUER: &str = "https://portal.example/";
const AUDIENCE: &str = "sekai-api";
const SIMPLE_KEY: &str = "simple-signing-key";

fn now() -> u64 {
    jsonwebtoken::get_current_timestamp()
}

/// Hydra-shaped access-token claims; `changes` sets (or, with `null`,
/// removes) claims.
fn claims(changes: serde_json::Value) -> serde_json::Value {
    let mut claims = serde_json::json!({
        "iss": ISSUER,
        "sub": "portal-user",
        "aud": [AUDIENCE],
        "exp": now() + 600,
        "iat": now(),
        "client_id": "bot-client",
        "scp": ["sekai"],
    });
    for (key, value) in changes.as_object().unwrap() {
        if value.is_null() {
            claims.as_object_mut().unwrap().remove(key);
        } else {
            claims[key] = value.clone();
        }
    }
    claims
}

/// A stand-in issuer serving its JWKS at `/.well-known/jwks.json` with a
/// settable status, body and delay (the reply is taken when the request
/// arrives), counting the fetches.
struct FakeIssuer {
    url: String,
    reply: Arc<Mutex<(u16, String)>>,
    delay: Arc<Mutex<Duration>>,
    /// Set: the next requests wait for [`Self::release`] before answering.
    hold: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
    hits: Arc<AtomicUsize>,
}

impl FakeIssuer {
    async fn new(body: String) -> Self {
        let reply = Arc::new(Mutex::new((200, body)));
        let delay = Arc::new(Mutex::new(Duration::ZERO));
        let hold = Arc::new(Mutex::new(None::<Arc<tokio::sync::Semaphore>>));
        let hits = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/.well-known/jwks.json",
            axum::routing::get({
                let (reply, delay, hold, hits) =
                    (reply.clone(), delay.clone(), hold.clone(), hits.clone());
                move || {
                    let (reply, delay, hold, hits) =
                        (reply.clone(), delay.clone(), hold.clone(), hits.clone());
                    async move {
                        // The reply as of the request (decided before it
                        // counts as a hit): a change while it waits is for
                        // the next one.
                        let (status, body) = reply.lock().clone();
                        let held = hold.lock().clone();
                        hits.fetch_add(1, Ordering::SeqCst);
                        if let Some(held) = held {
                            held.acquire().await.unwrap().forget();
                        }
                        let wait = *delay.lock();
                        tokio::time::sleep(wait).await;
                        (
                            StatusCode::from_u16(status).unwrap(),
                            [("content-type", "application/json")],
                            body,
                        )
                    }
                }
            }),
        );
        let url = crate::test_support::serve(app).await;
        Self {
            url,
            reply,
            delay,
            hold,
            hits,
        }
    }

    /// Hold the next requests until [`Self::release`].
    fn hold(&self) {
        *self.hold.lock() = Some(Arc::new(tokio::sync::Semaphore::new(0)));
    }

    /// Answer the held requests; later ones are answered at once.
    fn release(&self) {
        if let Some(held) = self.hold.lock().take() {
            held.add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        }
    }

    fn jwks_url(&self) -> String {
        format!("{}/.well-known/jwks.json", self.url)
    }

    fn set(&self, status: u16, body: String) {
        *self.reply.lock() = (status, body);
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

/// A URL nothing listens on.
fn dead_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{address}/.well-known/jwks.json")
}

fn temp_cache() -> PathBuf {
    std::env::temp_dir()
        .join(format!("haruki-jwks-{}", uuid::Uuid::new_v4()))
        .join("auth")
        .join("hydra_jwks.json")
}

fn settings(jwks_url: String) -> HydraSettings {
    HydraSettings {
        issuer: ISSUER.to_string(),
        jwks_url,
        audience: vec![AUDIENCE.to_string()],
        required_scopes: Vec::new(),
        region_scope_template: None,
        allowed_client_ids: Vec::new(),
        algorithms: vec![Algorithm::RS256, Algorithm::ES256],
        jwks_cache_path: None,
        jwks_refresh_interval: Duration::from_secs(3600),
        jwks_min_refresh_interval: Duration::ZERO,
        jwks_timeout: Duration::from_secs(2),
        leeway: Duration::from_secs(60),
        introspection: None,
    }
}

async fn hydra(settings: HydraSettings) -> HydraAuthenticator {
    let hydra = HydraAuthenticator::new(settings).unwrap();
    hydra.start().await;
    hydra
}

async fn issuer_with(keys: &[&test_keys::TestKey]) -> FakeIssuer {
    FakeIssuer::new(jwks(keys)).await
}

async fn check(
    hydra: &HydraAuthenticator,
    token: &str,
    server: &str,
) -> Result<AuthUser, AuthFailure> {
    hydra.authenticate(token, server).await
}

fn refused(status: StatusCode, message: &str) -> Result<String, AuthFailure> {
    Err((status, message.to_string()))
}

fn id(result: Result<AuthUser, AuthFailure>) -> Result<String, AuthFailure> {
    result.map(|user| user.id)
}

// --- Hydra token validation ------------------------------------------------

#[tokio::test]
async fn valid_rs256_and_es256_tokens_pass() {
    let issuer = issuer_with(&[rsa_a(), ec_a()]).await;
    let hydra = hydra(settings(issuer.jwks_url())).await;
    for key in [rsa_a(), ec_a()] {
        let user = check(&hydra, &key.sign(&claims(serde_json::json!({}))), "jp")
            .await
            .unwrap();
        assert_eq!(user.id, "portal-user", "{}", key.kid);
        assert_eq!(user.credential, "");
    }
    // No `sub` (a client-credentials token): the client id.
    let token = rsa_a().sign(&claims(serde_json::json!({"sub": null})));
    assert_eq!(id(check(&hydra, &token, "jp").await).unwrap(), "bot-client");
    // A single-string `aud` naming us passes too.
    let token = rsa_a().sign(&claims(serde_json::json!({"aud": AUDIENCE})));
    assert!(check(&hydra, &token, "jp").await.is_ok());
    let token = rsa_a().sign(&claims(serde_json::json!({"aud": ["other", AUDIENCE]})));
    assert!(check(&hydra, &token, "jp").await.is_ok());
}

#[tokio::test]
async fn registered_claims_are_enforced() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let hydra = hydra(settings(issuer.jwks_url())).await;
    let key = rsa_a();
    let cases = [
        (
            serde_json::json!({"exp": now() - 3600}),
            "Invalid token: ExpiredSignature",
        ),
        // Hydra tokens always expire: one without `exp` is refused.
        (
            serde_json::json!({"exp": null}),
            "Invalid token: Missing required claim: exp",
        ),
        (
            serde_json::json!({"nbf": now() + 3600}),
            "Invalid token: ImmatureSignature",
        ),
        (
            serde_json::json!({"iss": "https://other.example/"}),
            "Invalid token: InvalidIssuer",
        ),
        // The issuer is compared exactly (trailing slash included).
        (
            serde_json::json!({"iss": "https://portal.example"}),
            "Invalid token: InvalidIssuer",
        ),
        (
            serde_json::json!({"iss": null}),
            "Invalid token: Missing required claim: iss",
        ),
        (
            serde_json::json!({"aud": ["other-api"]}),
            "Invalid token: InvalidAudience",
        ),
        (
            serde_json::json!({"aud": null}),
            "Invalid token: Missing required claim: aud",
        ),
    ];
    for (changes, message) in cases {
        let token = key.sign(&claims(changes.clone()));
        assert_eq!(
            id(check(&hydra, &token, "jp").await),
            refused(StatusCode::UNAUTHORIZED, message),
            "{changes}"
        );
    }
}

// `exp` and `nbf` are checked with the configured leeway (default 60 s).
#[tokio::test]
async fn time_claims_use_the_configured_leeway() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let key = rsa_a();
    let just_expired = key.sign(&claims(serde_json::json!({"exp": now() - 30})));
    let not_yet = key.sign(&claims(serde_json::json!({"nbf": now() + 30})));
    let long_expired = key.sign(&claims(serde_json::json!({"exp": now() - 90})));

    let default = hydra(settings(issuer.jwks_url())).await;
    assert!(check(&default, &just_expired, "jp").await.is_ok());
    assert!(check(&default, &not_yet, "jp").await.is_ok());
    assert_eq!(
        id(check(&default, &long_expired, "jp").await),
        refused(StatusCode::UNAUTHORIZED, "Invalid token: ExpiredSignature")
    );

    let mut strict = settings(issuer.jwks_url());
    strict.leeway = Duration::ZERO;
    let strict = hydra(strict).await;
    assert_eq!(
        id(check(&strict, &just_expired, "jp").await),
        refused(StatusCode::UNAUTHORIZED, "Invalid token: ExpiredSignature")
    );
    assert_eq!(
        id(check(&strict, &not_yet, "jp").await),
        refused(StatusCode::UNAUTHORIZED, "Invalid token: ImmatureSignature")
    );

    let mut lenient = settings(issuer.jwks_url());
    lenient.leeway = Duration::from_secs(120);
    let lenient = hydra(lenient).await;
    assert!(check(&lenient, &long_expired, "jp").await.is_ok());
}

#[tokio::test]
async fn forged_and_malformed_tokens_are_refused() {
    let issuer = issuer_with(&[rsa_a(), ec_a()]).await;
    let mut only_es = settings(issuer.jwks_url());
    only_es.algorithms = vec![Algorithm::ES256];
    let es_only = hydra(only_es).await;
    let hydra = hydra(settings(issuer.jwks_url())).await;
    let good = claims(serde_json::json!({}));
    assert_eq!(
        id(check(&es_only, &rsa_a().sign(&good), "jp").await),
        refused(
            StatusCode::UNAUTHORIZED,
            "Invalid token: algorithm RS256 not accepted"
        )
    );
    // HS256 (a shared secret) is never accepted, whatever the key id.
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some("rsa-a".to_string());
    let hs = encode(&header, &good, &EncodingKey::from_secret(b"guess")).unwrap();
    assert_eq!(
        id(check(&hydra, &hs, "jp").await),
        refused(
            StatusCode::UNAUTHORIZED,
            "Invalid token: algorithm HS256 not accepted"
        )
    );
    // Signed with the RSA key but naming the EC key's id.
    assert_eq!(
        id(check(&hydra, &rsa_a().sign_as("ec-a", &good), "jp").await),
        refused(
            StatusCode::UNAUTHORIZED,
            "Invalid token: algorithm does not match the signing key"
        )
    );
    // Signed with an unpublished RSA key under a published id.
    assert_eq!(
        id(check(&hydra, &rsa_b().sign_as("rsa-a", &good), "jp").await),
        refused(StatusCode::UNAUTHORIZED, "Invalid token: InvalidSignature")
    );
    let no_kid = rsa_a().sign_as("", &good);
    assert_eq!(
        id(check(&hydra, &no_kid, "jp").await),
        refused(StatusCode::UNAUTHORIZED, "Invalid token: no key id (kid)")
    );
    let (status, message) = check(&hydra, "not-a-jwt", "jp").await.unwrap_err();
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(message.starts_with("Invalid token: "), "{message}");
}

#[tokio::test]
async fn required_and_region_scopes() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let mut scoped = settings(issuer.jwks_url());
    scoped.required_scopes = vec!["sekai".to_string()];
    scoped.region_scope_template = Some("sekai:{region}".to_string());
    let hydra_scoped = hydra(scoped).await;
    let key = rsa_a();
    let token = |scopes: serde_json::Value| key.sign(&claims(serde_json::json!({"scp": scopes})));

    let jp = token(serde_json::json!(["sekai", "sekai:jp"]));
    assert!(check(&hydra_scoped, &jp, "jp").await.is_ok());
    assert_eq!(
        id(check(&hydra_scoped, &jp, "en").await),
        refused(StatusCode::FORBIDDEN, "Not authorized for this server")
    );
    assert_eq!(
        id(check(&hydra_scoped, &token(serde_json::json!(["sekai:jp"])), "jp").await),
        refused(StatusCode::FORBIDDEN, "Insufficient scope")
    );
    // The RFC 9068 `scope` string counts as well as Hydra's `scp` list.
    let spaced = key.sign(&claims(
        serde_json::json!({"scp": null, "scope": "openid sekai sekai:en"}),
    ));
    assert!(check(&hydra_scoped, &spaced, "en").await.is_ok());
    assert!(check(&hydra_scoped, &spaced, "jp").await.is_err());

    // Without a template a token with the required scopes reaches every
    // region.
    let mut unscoped = settings(issuer.jwks_url());
    unscoped.required_scopes = vec!["sekai".to_string()];
    let hydra_any = hydra(unscoped).await;
    let plain = token(serde_json::json!(["sekai"]));
    for region in crate::config::ServerRegion::ALL.map(|region| region.as_str()) {
        assert!(check(&hydra_any, &plain, region).await.is_ok(), "{region}");
    }
    assert_eq!(
        id(check(&hydra_any, &token(serde_json::json!([])), "jp").await),
        refused(StatusCode::FORBIDDEN, "Insufficient scope")
    );
}

/// The claims of an OpenID Connect ID token Hydra issues to `bot-client`
/// alongside an access token: `aud` is the client id, no `client_id`, no
/// scopes, `at_hash` / `nonce` / `auth_time` / `sid`.
fn id_token_claims(changes: serde_json::Value) -> serde_json::Value {
    let mut claims = serde_json::json!({
        "iss": ISSUER,
        "sub": "portal-user",
        "aud": ["bot-client"],
        "exp": now() + 600,
        "iat": now(),
        "auth_time": now(),
        "rat": now(),
        "at_hash": "q0XjzDYqoZ9Ifw8dP6bLGw",
        "nonce": "n-0S6_WzA2Mj",
        "sid": "3f5d1f3a-6a5b-4d7c-9a77-2a0c7d1e5f10",
        "jti": "d3b0f1c4",
    });
    for (key, value) in changes.as_object().unwrap() {
        if value.is_null() {
            claims.as_object_mut().unwrap().remove(key);
        } else {
            claims[key] = value.clone();
        }
    }
    claims
}

// An ID token is signed with the issuer's keys too. With the audience set
// to a client id (or not checked) it would pass every other check, so it
// is refused on its own shape, whatever audience and issuer are configured.
#[tokio::test]
async fn id_tokens_are_never_access_tokens() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let mut client_audience = settings(issuer.jwks_url());
    client_audience.audience = vec!["bot-client".to_string()];
    let mut no_audience = settings(issuer.jwks_url());
    no_audience.audience = Vec::new();
    no_audience.required_scopes = Vec::new();
    let key = rsa_a();
    for settings in [client_audience, no_audience] {
        let hydra = hydra(settings).await;
        // The access token of the same client passes.
        let access = key.sign(&claims(serde_json::json!({"aud": ["bot-client"]})));
        assert!(check(&hydra, &access, "jp").await.is_ok());
        for (changes, message) in [
            (
                serde_json::json!({}),
                "Invalid token: an ID token is not an access token",
            ),
            (
                serde_json::json!({"nonce": null}),
                "Invalid token: an ID token is not an access token",
            ),
            (
                serde_json::json!({"nonce": null, "at_hash": null, "c_hash": "x"}),
                "Invalid token: an ID token is not an access token",
            ),
            // Even with the client's id copied in.
            (
                serde_json::json!({"client_id": "bot-client"}),
                "Invalid token: an ID token is not an access token",
            ),
            // Without the hash claims: no client_id is enough.
            (
                serde_json::json!({"nonce": null, "at_hash": null}),
                "Invalid token: no client_id (not an access token)",
            ),
        ] {
            let token = key.sign(&id_token_claims(changes.clone()));
            assert_eq!(
                id(check(&hydra, &token, "jp").await),
                refused(StatusCode::UNAUTHORIZED, message),
                "{changes}"
            );
        }
        // An access token with an empty client_id is refused as well.
        let token = key.sign(&claims(
            serde_json::json!({"aud": ["bot-client"], "client_id": ""}),
        ));
        assert_eq!(
            id(check(&hydra, &token, "jp").await),
            refused(
                StatusCode::UNAUTHORIZED,
                "Invalid token: no client_id (not an access token)"
            )
        );
    }
}

#[tokio::test]
async fn the_header_type_must_be_an_access_token_type() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let hydra = hydra(settings(issuer.jwks_url())).await;
    let key = rsa_a();
    let good = claims(serde_json::json!({}));
    for typ in [
        None,
        Some("JWT"),
        Some("jwt"),
        Some("at+jwt"),
        Some("AT+JWT"),
        Some("application/at+jwt"),
    ] {
        assert!(
            check(&hydra, &key.sign_typed(typ, &good), "jp")
                .await
                .is_ok(),
            "{typ:?}"
        );
    }
    for typ in ["id_token+jwt", "logout+jwt", "JOSE", "application/jwt+x"] {
        assert_eq!(
            id(check(&hydra, &key.sign_typed(Some(typ), &good), "jp").await),
            refused(
                StatusCode::UNAUTHORIZED,
                &format!("Invalid token: token type {typ:?} is not an access token")
            ),
            "{typ}"
        );
    }
    // The type is unverified and its length the caller's choice: the
    // refusal (and the log line) quote at most 32 characters of it.
    let long = format!("x{}", "y".repeat(4096));
    assert_eq!(
        id(check(&hydra, &key.sign_typed(Some(&long), &good), "jp").await),
        refused(
            StatusCode::UNAUTHORIZED,
            &format!(
                "Invalid token: token type {:?}... is not an access token",
                &long[..32]
            )
        )
    );
}

#[tokio::test]
async fn allowed_client_ids_are_enforced() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let mut allowed = settings(issuer.jwks_url());
    allowed.allowed_client_ids = vec!["bot-client".to_string(), "cloud".to_string()];
    let hydra = hydra(allowed).await;
    let key = rsa_a();
    for client in ["bot-client", "cloud"] {
        let token = key.sign(&claims(serde_json::json!({"client_id": client})));
        assert!(check(&hydra, &token, "jp").await.is_ok(), "{client}");
    }
    let other = key.sign(&claims(serde_json::json!({"client_id": "someone-else"})));
    assert_eq!(
        id(check(&hydra, &other, "jp").await),
        refused(StatusCode::FORBIDDEN, "Client not allowed")
    );
    // Without the list any client of the issuer passes.
    let open = self::hydra(settings(issuer.jwks_url())).await;
    assert!(check(&open, &other, "jp").await.is_ok());
}

// --- The signing keys --------------------------------------------------------

#[tokio::test]
async fn an_unknown_kid_refetches_the_keys_once_rotated() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let hydra = hydra(settings(issuer.jwks_url())).await;
    assert_eq!(issuer.hits(), 1, "the startup fetch");
    let rotated = rsa_b().sign(&claims(serde_json::json!({})));
    // Not published yet: one fetch, still unknown.
    assert_eq!(
        id(check(&hydra, &rotated, "jp").await),
        refused(
            StatusCode::UNAUTHORIZED,
            "Invalid token: unknown signing key"
        )
    );
    assert_eq!(issuer.hits(), 2);
    // The issuer rotates: the next token with the new id fetches again.
    issuer.set(200, jwks(&[rsa_a(), rsa_b()]));
    assert!(check(&hydra, &rotated, "jp").await.is_ok());
    assert_eq!(issuer.hits(), 3);
    // Known now: no fetch.
    assert!(check(&hydra, &rotated, "jp").await.is_ok());
    assert_eq!(issuer.hits(), 3);
    // The old key retired: its tokens are refused after the next fetch.
    issuer.set(200, jwks(&[rsa_b()]));
    hydra.jwks().refresh().await.unwrap();
    let old = rsa_a().sign(&claims(serde_json::json!({})));
    assert!(check(&hydra, &old, "jp").await.is_err());
}

#[tokio::test]
async fn unknown_kid_fetches_are_rate_limited_and_single_flight() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let mut limited = settings(issuer.jwks_url());
    limited.jwks_min_refresh_interval = Duration::from_secs(3600);
    let hydra = Arc::new(hydra(limited).await);
    assert_eq!(issuer.hits(), 1);
    // A forged key id on every request must not make each one fetch: the
    // first one fetches (the startup fetch does not use up the window),
    // the others within the interval do not.
    let forged = rsa_b().sign_as("forged", &claims(serde_json::json!({})));
    for _ in 0..5 {
        assert!(check(&hydra, &forged, "jp").await.is_err());
    }
    assert_eq!(issuer.hits(), 2);
    // A scheduled fetch does not reopen the window either.
    hydra.jwks().refresh().await.unwrap();
    assert!(check(&hydra, &forged, "jp").await.is_err());
    assert_eq!(issuer.hits(), 3);

    // Concurrent requests share one fetch: the ones that wait for it find
    // it done (it started after they arrived) or the window used up.
    let mut quick = settings(issuer.jwks_url());
    quick.jwks_min_refresh_interval = Duration::from_secs(5);
    let quick = Arc::new(self::hydra(quick).await);
    assert_eq!(issuer.hits(), 4);
    *issuer.delay.lock() = Duration::from_millis(200);
    let calls = (0..8).map(|_| {
        let quick = quick.clone();
        let forged = forged.clone();
        tokio::spawn(async move { check(&quick, &forged, "jp").await })
    });
    for call in futures::future::join_all(calls).await {
        assert!(call.unwrap().is_err());
    }
    assert_eq!(issuer.hits(), 5, "one fetch for eight requests");
}

// A scheduled fetch must not use up the window of the fetch an unknown key
// id triggers: right after it, a token with a key the issuer has just
// rotated in still fetches the set (once) and passes.
#[tokio::test]
async fn a_scheduled_fetch_never_delays_a_rotated_key() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let mut limited = settings(issuer.jwks_url());
    limited.jwks_min_refresh_interval = Duration::from_secs(3600);
    let hydra = hydra(limited).await;
    assert_eq!(issuer.hits(), 1, "the startup fetch");
    // The scheduled refresh at t (what `spawn_refresh` runs).
    hydra.jwks().refresh().await.unwrap();
    assert_eq!(issuer.hits(), 2);
    issuer.set(200, jwks(&[rsa_a(), rsa_b()]));
    // A token with the new key id at t + 1 s.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let rotated = rsa_b().sign(&claims(serde_json::json!({})));
    assert_eq!(
        id(check(&hydra, &rotated, "jp").await).unwrap(),
        "portal-user"
    );
    assert_eq!(issuer.hits(), 3, "one fetch for the new key id");
    // That fetch did use up the window: a forged id now fetches nothing.
    let forged = rsa_b().sign_as("forged", &claims(serde_json::json!({})));
    assert!(check(&hydra, &forged, "jp").await.is_err());
    assert_eq!(issuer.hits(), 3);
}

// A fetch already running when a token with an unknown key id arrives may
// predate the rotation: the token waits for it, then fetches on its own.
#[tokio::test]
async fn a_fetch_running_before_the_token_arrived_is_not_its_own() {
    let issuer = issuer_with(&[rsa_a()]).await;
    // The held fetch must not time out however slowly a loaded machine
    // runs this test: the order comes from the sync points below.
    let mut patient = settings(issuer.jwks_url());
    patient.jwks_timeout = Duration::from_secs(60);
    let hydra = Arc::new(hydra(patient).await);
    assert_eq!(issuer.hits(), 1);
    // A scheduled fetch is running on the old set: the issuer has decided
    // its answer and holds it until released (sync points, no timing).
    issuer.hold();
    let scheduled = tokio::spawn({
        let hydra = hydra.clone();
        async move { hydra.jwks().refresh().await }
    });
    while issuer.hits() < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The issuer rotates while it runs; the old set is what it returns.
    issuer.set(200, jwks(&[rsa_a(), rsa_b()]));
    let rotated = rsa_b().sign(&claims(serde_json::json!({})));
    let check_rotated = tokio::spawn({
        let hydra = hydra.clone();
        async move { check(&hydra, &rotated, "jp").await }
    });
    // The test runtime is single-threaded: yielding lets the check run
    // until it waits for the running fetch (nothing before that waits).
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    if check_rotated.is_finished() {
        panic!(
            "the check did not wait for the running fetch: {:?}, the fetch: {:?}, hits {}",
            check_rotated.await.unwrap().map(|u| u.id),
            scheduled.await.unwrap(),
            issuer.hits()
        );
    }
    assert_eq!(issuer.hits(), 2, "and has not fetched yet");
    issuer.release();
    scheduled.await.unwrap().unwrap();
    assert_eq!(
        id(check_rotated.await.unwrap()).unwrap(),
        "portal-user",
        "fetched again after the running fetch"
    );
    assert_eq!(issuer.hits(), 3);
}

// A token that waited for a running fetch which then failed must not start
// a second one: with no key loaded, the 503 would otherwise take two fetch
// timeouts. It does not use up the unknown-kid window either.
#[tokio::test]
async fn a_token_that_waited_for_a_failed_fetch_does_not_fetch_again() {
    let issuer = issuer_with(&[rsa_a()]).await;
    issuer.set(500, "down".to_string());
    let mut limited = settings(issuer.jwks_url());
    limited.jwks_min_refresh_interval = Duration::from_secs(3600);
    let hydra = Arc::new(hydra(limited).await);
    assert_eq!(issuer.hits(), 1, "the startup fetch");
    assert!(!hydra.jwks().has_keys());
    // A scheduled fetch is running (slowly) and will fail.
    *issuer.delay.lock() = Duration::from_millis(400);
    let scheduled = tokio::spawn({
        let hydra = hydra.clone();
        async move { hydra.jwks().refresh().await }
    });
    while issuer.hits() < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let token = rsa_a().sign(&claims(serde_json::json!({})));
    let waiting = tokio::spawn({
        let hydra = hydra.clone();
        let token = token.clone();
        async move { check(&hydra, &token, "jp").await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(scheduled.await.unwrap().is_err());
    assert_eq!(
        id(waiting.await.unwrap()),
        refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "Token signing keys unavailable"
        )
    );
    assert_eq!(issuer.hits(), 2, "no second fetch after the failed one");
    // The window is still open: once the issuer answers, the next token
    // fetches and passes.
    *issuer.delay.lock() = Duration::ZERO;
    issuer.set(200, jwks(&[rsa_a()]));
    assert_eq!(
        id(check(&hydra, &token, "jp").await).unwrap(),
        "portal-user"
    );
    assert_eq!(issuer.hits(), 3);
}

#[tokio::test]
async fn a_failed_fetch_keeps_the_keys_in_use() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let hydra = hydra(settings(issuer.jwks_url())).await;
    let token = rsa_a().sign(&claims(serde_json::json!({})));
    for (status, body) in [
        (500, "oops".to_string()),
        (200, "not json".to_string()),
        (200, r#"{"keys":[]}"#.to_string()),
        // Only a symmetric key: nothing usable.
        (
            200,
            r#"{"keys":[{"kty":"oct","kid":"x","k":"c2VjcmV0"}]}"#.to_string(),
        ),
    ] {
        issuer.set(status, body.clone());
        assert!(hydra.jwks().refresh().await.is_err(), "{status} {body}");
        assert!(check(&hydra, &token, "jp").await.is_ok(), "{status} {body}");
    }
    let status = hydra.status();
    assert_eq!(status.keys, 1);
    assert_eq!(status.source, KeySource::Remote);
    assert!(status.last_failure_at.is_some());
    assert!(status.last_refresh_at.is_some());
}

#[tokio::test]
async fn a_slow_issuer_is_bounded_by_the_timeout() {
    let issuer = issuer_with(&[rsa_a()]).await;
    *issuer.delay.lock() = Duration::from_secs(10);
    let mut slow = settings(issuer.jwks_url());
    slow.jwks_timeout = Duration::from_secs(1);
    let started = std::time::Instant::now();
    let hydra = hydra(slow).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "start is bounded"
    );
    assert!(!hydra.jwks().has_keys());
    // No key at all: the token cannot be checked, which is not the
    // caller's fault.
    let token = rsa_a().sign(&claims(serde_json::json!({})));
    assert_eq!(
        id(check(&hydra, &token, "jp").await),
        refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "Token signing keys unavailable"
        )
    );
}

#[tokio::test]
async fn the_disk_cache_covers_an_issuer_outage_across_a_restart() {
    let cache = temp_cache();
    let issuer = issuer_with(&[rsa_a(), ec_a()]).await;
    let mut cached = settings(issuer.jwks_url());
    cached.jwks_cache_path = Some(cache.clone());
    let first = hydra(cached.clone()).await;
    assert_eq!(first.status().source, KeySource::Remote);
    assert!(cache.exists(), "written after the fetch");
    drop(first);

    // The issuer is down when the node restarts: the cached keys validate.
    cached.jwks_url = dead_url();
    let restarted = hydra(cached.clone()).await;
    let status = restarted.status();
    assert_eq!((status.keys, status.source), (2, KeySource::Disk));
    assert!(status.last_refresh_at.is_none());
    assert!(status.last_failure_at.is_some());
    for key in [rsa_a(), ec_a()] {
        let token = key.sign(&claims(serde_json::json!({})));
        assert!(check(&restarted, &token, "jp").await.is_ok(), "{}", key.kid);
    }
    // A broken cache file is ignored (and never fatal).
    std::fs::write(&cache, "garbage").unwrap();
    let broken = hydra(cached).await;
    assert_eq!(broken.status().source, KeySource::None);
    std::fs::remove_dir_all(cache.parent().unwrap().parent().unwrap()).unwrap();
}

#[test]
fn only_signing_keys_with_an_id_are_used() {
    let mut enc = rsa_b().jwk();
    enc["use"] = "enc".into();
    enc["kid"] = "enc".into();
    let mut no_kid = ec_a().jwk();
    no_kid.as_object_mut().unwrap().remove("kid");
    let mut wrong_alg = rsa_b().jwk();
    wrong_alg["kid"] = "wrong-alg".into();
    wrong_alg["alg"] = "ES256".into();
    let body = serde_json::json!({"keys": [
        rsa_a().jwk(),
        enc,
        no_kid,
        wrong_alg,
        {"kty": "oct", "kid": "hmac", "k": "c2VjcmV0"},
        {"kty": "weird", "kid": "weird"},
    ]});
    let keys = parse_key_set(body.to_string().as_bytes()).unwrap();
    assert_eq!(keys.keys().collect::<Vec<_>>(), ["rsa-a"]);
    assert_eq!(keys["rsa-a"].algorithm, Some(Algorithm::RS256));
    assert!(parse_key_set(br#"{"keys":[]}"#).is_err());
    assert!(parse_key_set(b"[]").is_err());
}

// --- Dispatch ----------------------------------------------------------------

async fn simple() -> SimpleJwtAuthenticator {
    let db = crate::test_support::auth_db().await;
    db.execute_unprepared(
        "INSERT INTO sekai_users (id, credential, remark) VALUES ('user', 'credential', '')",
    )
    .await
    .unwrap();
    db.execute_unprepared("INSERT INTO sekai_user_servers (user_id, server) VALUES ('user', 'jp')")
        .await
        .unwrap();
    SimpleJwtAuthenticator::new(SIMPLE_KEY.to_string(), db, Default::default())
}

fn simple_token(secret: &str) -> String {
    encode(
        &Header::default(),
        &serde_json::json!({"uid": "user", "credential": "credential"}),
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap()
}

fn headers(simple: Option<&str>, authorization: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Some(token) = simple {
        headers.insert(
            "x-haruki-sekai-token",
            HeaderValue::from_str(token).unwrap(),
        );
    }
    if let Some(value) = authorization {
        headers.insert("authorization", HeaderValue::from_str(value).unwrap());
    }
    headers
}

async fn authorize(
    auth: &Auth,
    simple: Option<&str>,
    bearer: Option<&str>,
) -> Result<String, AuthFailure> {
    auth.authorize(&headers(simple, bearer), "/api/jp/system")
        .await
        .map(|user| {
            user.map(|user| user.id)
                .unwrap_or_else(|| "<open>".to_string())
        })
}

#[tokio::test]
async fn every_combination_of_schemes_dispatches_by_header() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let issuer = issuer_with(&[rsa_a()]).await;
    let good_simple = simple_token(SIMPLE_KEY);
    let bad_simple = simple_token("wrong-key");
    let good_bearer = format!("Bearer {}", rsa_a().sign(&claims(serde_json::json!({}))));
    let bad_bearer = format!(
        "Bearer {}",
        rsa_a().sign(&claims(serde_json::json!({"aud": ["other"]})))
    );
    let missing = refused(StatusCode::UNAUTHORIZED, "Missing token");
    let simple_bad = || {
        Err::<String, _>((
            StatusCode::UNAUTHORIZED,
            "Invalid token: InvalidSignature".to_string(),
        ))
    };
    let hydra_bad = refused(StatusCode::UNAUTHORIZED, "Invalid token: InvalidAudience");

    // Open: nothing is read, any token is ignored.
    let open = Auth::open();
    assert!(open.is_open());
    assert_eq!(authorize(&open, None, None).await.unwrap(), "<open>");
    assert_eq!(
        authorize(&open, Some("garbage"), Some("Bearer garbage"))
            .await
            .unwrap(),
        "<open>"
    );
    assert_eq!(
        capture.counter(names::AUTH_REQUESTS, &[]),
        0,
        "open mode counts nothing"
    );

    // Simple JWT only: the Authorization header is not even looked at.
    let simple_only = Auth::new(Some(simple().await), None);
    assert_eq!(
        authorize(&simple_only, Some(&good_simple), None)
            .await
            .unwrap(),
        "user"
    );
    assert_eq!(
        authorize(&simple_only, None, Some(&good_bearer)).await,
        missing
    );
    assert_eq!(
        authorize(&simple_only, Some(&bad_simple), Some(&good_bearer)).await,
        simple_bad()
    );

    // Hydra only: an x-haruki-sekai-token is ignored.
    let hydra_only = Auth::new(None, Some(hydra(settings(issuer.jwks_url())).await));
    assert_eq!(
        authorize(&hydra_only, None, Some(&good_bearer))
            .await
            .unwrap(),
        "portal-user"
    );
    assert_eq!(
        authorize(&hydra_only, Some(&good_simple), None).await,
        missing
    );
    assert_eq!(
        authorize(&hydra_only, Some(&good_simple), Some(&bad_bearer)).await,
        hydra_bad
    );

    // Both: each header goes to its own scheme, and a refused token is never
    // retried with the other one.
    let both = Auth::new(
        Some(simple().await),
        Some(hydra(settings(issuer.jwks_url())).await),
    );
    assert_eq!(
        authorize(&both, Some(&good_simple), None).await.unwrap(),
        "user"
    );
    assert_eq!(
        authorize(&both, None, Some(&good_bearer)).await.unwrap(),
        "portal-user"
    );
    assert_eq!(
        authorize(&both, Some(&bad_simple), Some(&good_bearer)).await,
        simple_bad()
    );
    assert_eq!(authorize(&both, None, Some(&bad_bearer)).await, hydra_bad);
    // With both headers the simple token decides.
    assert_eq!(
        authorize(&both, Some(&good_simple), Some(&bad_bearer))
            .await
            .unwrap(),
        "user"
    );
    assert_eq!(authorize(&both, None, None).await, missing);

    // Malformed Authorization headers.
    for (value, message) in [
        ("Basic dXNlcjpwYXNz", "Unsupported authorization scheme"),
        ("Bearer", "Unsupported authorization scheme"),
        ("Bearer    ", "Unsupported authorization scheme"),
        (
            good_bearer.trim_start_matches("Bearer "),
            "Unsupported authorization scheme",
        ),
    ] {
        assert_eq!(
            authorize(&hydra_only, None, Some(value)).await,
            refused(StatusCode::UNAUTHORIZED, message),
            "{value}"
        );
    }
    // The scheme name is case-insensitive.
    let lower = good_bearer.replacen("Bearer", "bearer", 1);
    assert!(authorize(&hydra_only, None, Some(&lower)).await.is_ok());
    // A header value that is not text.
    let mut binary = HeaderMap::new();
    binary.insert("authorization", HeaderValue::from_bytes(&[0xff]).unwrap());
    assert_eq!(
        hydra_only
            .authorize(&binary, "/api/jp/system")
            .await
            .unwrap_err(),
        (StatusCode::UNAUTHORIZED, "Invalid token header".to_string())
    );

    // Every verdict above, by scheme and fixed reason.
    let count = |method, result, reason| {
        capture.counter(
            names::AUTH_REQUESTS,
            &[("method", method), ("result", result), ("reason", reason)],
        )
    };
    assert_eq!(count("simple_jwt", "accepted", "ok"), 3);
    assert_eq!(count("hydra", "accepted", "ok"), 3);
    assert_eq!(count("simple_jwt", "rejected", "invalid_token"), 2);
    assert_eq!(count("hydra", "rejected", "invalid_token"), 2);
    assert_eq!(count("none", "rejected", "missing_token"), 3);
    assert_eq!(count("hydra", "rejected", "unsupported_scheme"), 4);
    assert_eq!(count("hydra", "rejected", "invalid_header"), 1);
    assert_eq!(capture.counter(names::AUTH_REQUESTS, &[]), 18);
}

// A library user that fills `AppState::auth` with a default, or builds an
// `Auth` with no scheme, must never get open mode by accident: only
// `Auth::open()` (or a config with both schemes off) is open.
#[tokio::test]
async fn an_auth_without_a_scheme_refuses_unless_asked_to_be_open() {
    let good_simple = simple_token(SIMPLE_KEY);
    let missing = refused(StatusCode::UNAUTHORIZED, "Missing token");
    for (name, auth) in [
        ("Auth::default()", Auth::default()),
        ("Auth::new(None, None)", Auth::new(None, None)),
        ("Auth::deny_all()", Auth::deny_all()),
        (
            "Arc::<Auth>::default()",
            Arc::try_unwrap(Arc::<Auth>::default()).ok().unwrap(),
        ),
    ] {
        assert!(!auth.is_open(), "{name}");
        assert_eq!(authorize(&auth, None, None).await, missing, "{name}");
        assert_eq!(
            authorize(&auth, Some(&good_simple), Some("Bearer garbage")).await,
            missing,
            "{name}"
        );
        assert_eq!(auth.health(), None, "{name}: no /health field");
    }
    assert!(Auth::open().is_open());
}

#[tokio::test]
async fn the_server_comes_from_the_path() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let mut scoped = settings(issuer.jwks_url());
    scoped.region_scope_template = Some("sekai:{region}".to_string());
    let auth = Auth::new(None, Some(hydra(scoped).await));
    let bearer = format!(
        "Bearer {}",
        rsa_a().sign(&claims(serde_json::json!({"scp": ["sekai:tw"]})))
    );
    let headers = headers(None, Some(&bearer));
    for path in ["/api/tw/system", "/api/TW/system", "/image/tw/mysekai/1/2"] {
        assert!(auth.authorize(&headers, path).await.is_ok(), "{path}");
    }
    assert!(auth.authorize(&headers, "/api/jp/system").await.is_err());
}

#[test]
fn extract_server_uses_the_segment_after_the_prefix() {
    assert_eq!(extract_server_from_path("/api/jp/system"), "jp");
    assert_eq!(extract_server_from_path("/jp/system"), "jp");
    assert_eq!(extract_server_from_path("/"), "");
    assert_eq!(extract_server_from_path("/api"), "");
    assert_eq!(extract_server_from_path("/image/tw/mysekai/1/2"), "tw");
    assert_eq!(extract_server_from_path("/API/EN/system"), "en");
}

#[tokio::test]
async fn health_reports_open_mode_and_hydra_keys_only() {
    assert_eq!(
        serde_json::to_value(Auth::open().health()).unwrap(),
        serde_json::json!({"mode": "open"})
    );
    // A simple-JWT-only node: no field, its /health is unchanged.
    assert_eq!(Auth::new(Some(simple().await), None).health(), None);
    let issuer = issuer_with(&[rsa_a(), ec_a()]).await;
    let auth = Auth::new(None, Some(hydra(settings(issuer.jwks_url())).await));
    let health = serde_json::to_value(auth.health()).unwrap();
    assert_eq!(health["mode"], "enforced");
    assert_eq!(health["hydra"]["keys"], 2);
    assert_eq!(health["hydra"]["source"], "remote");
    assert!(health["hydra"]["lastRefreshAt"].as_u64().is_some());
    assert!(health["hydra"].get("lastFailureAt").is_none());
}

#[tokio::test]
async fn from_settings_builds_the_configured_schemes() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let config: crate::config::Config = serde_yaml::from_str(&format!(
        "backend: {{sekai_user_jwt_signing_key: {SIMPLE_KEY}}}\n\
         database: {{enabled: true, dsn: 'sqlite::memory:'}}\n\
         auth:\n  hydra:\n    enabled: true\n    issuer: '{ISSUER}'\n    jwks_url: '{}'\n    \
         audience: {AUDIENCE}\n    jwks_cache_path: ''\n",
        issuer.jwks_url()
    ))
    .unwrap();
    let settings = config.auth_settings().unwrap();
    let db = crate::test_support::auth_db().await;
    let auth = Auth::from_settings(&settings, Some(&db), &Default::default())
        .await
        .unwrap();
    assert!(!auth.is_open());
    assert!(
        auth.hydra().unwrap().jwks().has_keys(),
        "keys fetched at start"
    );
    // Simple JWT on without a users database cannot be built.
    assert!(Auth::from_settings(&settings, None, &Default::default())
        .await
        .is_err());
    // The simple JWT leeway reaches the authenticator: with none, a token
    // expired 30 s ago is refused before the users database is asked
    // (which, empty, would answer `User not found`).
    let expired = encode(
        &Header::default(),
        &serde_json::json!({"uid": "user", "credential": "credential", "exp": now() - 30}),
        &EncodingKey::from_secret(SIMPLE_KEY.as_bytes()),
    )
    .unwrap();
    for (leeway, expected) in [
        ("", "User not found"),
        ("leeway_secs: 0", "Invalid token: ExpiredSignature"),
    ] {
        let config: crate::config::Config = serde_yaml::from_str(&format!(
            "backend: {{sekai_user_jwt_signing_key: {SIMPLE_KEY}}}\n\
             database: {{enabled: true, dsn: 'sqlite::memory:'}}\n\
             auth: {{simple_jwt: {{enabled: true, {leeway}}}}}\n"
        ))
        .unwrap();
        let settings = config.auth_settings().unwrap();
        let auth = Auth::from_settings(&settings, Some(&db), &Default::default())
            .await
            .unwrap();
        assert_eq!(
            authorize(&auth, Some(&expired), None).await,
            Err((StatusCode::UNAUTHORIZED, expected.to_string())),
            "{leeway}"
        );
    }
    let open = crate::config::Config::auth_settings(&serde_yaml::from_str("backend: {}").unwrap())
        .unwrap();
    assert!(Auth::from_settings(&open, None, &Default::default())
        .await
        .unwrap()
        .is_open());
}

// --- Opaque tokens (introspection) -----------------------------------------

/// The recorded requests of [`FakeIntrospection`]: form token, `authorization`.
type IntrospectionRequests = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// A stand-in introspection endpoint: answers per token (`{"active": false}`
/// for an unknown one) with a settable status, recording each request's
/// form token and `authorization` header.
struct FakeIntrospection {
    url: String,
    answers: Arc<Mutex<std::collections::HashMap<String, serde_json::Value>>>,
    status: Arc<Mutex<u16>>,
    /// How long each answer takes.
    delay: Arc<Mutex<Duration>>,
    requests: IntrospectionRequests,
}

impl FakeIntrospection {
    async fn new() -> Self {
        let answers = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let status = Arc::new(Mutex::new(200));
        let delay = Arc::new(Mutex::new(Duration::ZERO));
        let requests = IntrospectionRequests::default();
        let app = axum::Router::new().route(
            "/admin/oauth2/introspect",
            axum::routing::post({
                let (answers, status, delay, requests) = (
                    answers.clone(),
                    status.clone(),
                    delay.clone(),
                    requests.clone(),
                );
                move |headers: HeaderMap, body: String| {
                    let (answers, status, delay, requests) = (
                        answers.clone(),
                        status.clone(),
                        delay.clone(),
                        requests.clone(),
                    );
                    async move {
                        assert_eq!(
                            headers.get("content-type").unwrap(),
                            "application/x-www-form-urlencoded"
                        );
                        let token = reqwest::Url::parse(&format!("form:?{body}"))
                            .unwrap()
                            .query_pairs()
                            .find(|(key, _)| key == "token")
                            .map(|(_, value)| value.into_owned())
                            .unwrap_or_default();
                        let bearer = headers
                            .get("authorization")
                            .map(|value| value.to_str().unwrap().to_string());
                        requests.lock().push((token.clone(), bearer));
                        let pause = *delay.lock();
                        tokio::time::sleep(pause).await;
                        let answer = answers
                            .lock()
                            .get(&token)
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!({"active": false}));
                        (
                            StatusCode::from_u16(*status.lock()).unwrap(),
                            [("content-type", "application/json")],
                            answer.to_string(),
                        )
                    }
                }
            }),
        );
        let url = crate::test_support::serve(app).await;
        Self {
            url: format!("{url}/admin/oauth2/introspect"),
            answers,
            status,
            delay,
            requests,
        }
    }

    fn answer(&self, token: &str, answer: serde_json::Value) {
        self.answers.lock().insert(token.to_string(), answer);
    }

    fn asked(&self) -> usize {
        self.requests.lock().len()
    }
}

/// What Hydra answers about an active access token of `bot-client`;
/// `changes` sets (or, with `null`, removes) fields.
fn introspected(changes: serde_json::Value) -> serde_json::Value {
    let mut answer = serde_json::json!({
        "active": true,
        "sub": "portal-user",
        "client_id": "bot-client",
        "scope": "openid sekai sekai:jp",
        "exp": now() + 600,
        "iat": now(),
        "iss": ISSUER,
        "aud": [AUDIENCE],
        "token_type": "Bearer",
        "token_use": "access_token",
    });
    for (key, value) in changes.as_object().unwrap() {
        if value.is_null() {
            answer.as_object_mut().unwrap().remove(key);
        } else {
            answer[key] = value.clone();
        }
    }
    answer
}

fn introspecting(jwks_url: String, endpoint: &str, cache: Duration) -> HydraSettings {
    let mut settings = settings(jwks_url);
    settings.required_scopes = vec!["sekai".to_string()];
    settings.region_scope_template = Some("sekai:{region}".to_string());
    settings.introspection = Some(crate::config::IntrospectionSettings {
        url: endpoint.to_string(),
        token: "admin-secret".to_string(),
        timeout: Duration::from_secs(2),
        cache_ttl: cache,
        cache_max_entries: 20,
        max_concurrent: 4,
        queue_wait: Duration::from_millis(300),
        token_prefix: String::new(),
    });
    settings
}

// An opaque token is accepted only as an active access token of the issuer
// that passes every check a JWT's claims go through; JWTs never reach the
// endpoint.
#[tokio::test]
async fn opaque_tokens_are_checked_through_introspection() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let endpoint = FakeIntrospection::new().await;
    let hydra = hydra(introspecting(
        issuer.jwks_url(),
        &endpoint.url,
        Duration::ZERO,
    ))
    .await;
    let opaque = "ory_at_abc.def+/=";
    endpoint.answer(opaque, introspected(serde_json::json!({})));
    assert_eq!(
        id(check(&hydra, opaque, "jp").await).unwrap(),
        "portal-user"
    );
    assert_eq!(
        endpoint.requests.lock()[0],
        (opaque.to_string(), Some("Bearer admin-secret".to_string())),
        "the form carries the token, the endpoint gets its bearer"
    );

    let unauthorized = |message: &str| refused(StatusCode::UNAUTHORIZED, message);
    let cases = [
        (
            serde_json::json!({"active": false}),
            unauthorized("Invalid token: token is not active"),
        ),
        (
            serde_json::json!({"token_use": "refresh_token"}),
            unauthorized("Invalid token: not an access token"),
        ),
        (
            serde_json::json!({"iss": "https://other.example/"}),
            unauthorized("Invalid token: InvalidIssuer"),
        ),
        (
            serde_json::json!({"exp": null}),
            unauthorized("Invalid token: Missing required claim: exp"),
        ),
        (
            serde_json::json!({"exp": now() - 3600}),
            unauthorized("Invalid token: ExpiredSignature"),
        ),
        (
            serde_json::json!({"nbf": now() + 3600}),
            unauthorized("Invalid token: ImmatureSignature"),
        ),
        (
            serde_json::json!({"aud": ["other-api"]}),
            unauthorized("Invalid token: InvalidAudience"),
        ),
        (
            serde_json::json!({"aud": null}),
            unauthorized("Invalid token: Missing required claim: aud"),
        ),
        (
            serde_json::json!({"client_id": null}),
            unauthorized("Invalid token: no client_id (not an access token)"),
        ),
        (
            serde_json::json!({"scope": "openid sekai:jp"}),
            refused(StatusCode::FORBIDDEN, "Insufficient scope"),
        ),
        (
            serde_json::json!({"scope": "sekai sekai:en"}),
            refused(StatusCode::FORBIDDEN, "Not authorized for this server"),
        ),
        // Absent `iss` and `token_use` (another RFC 7662 server) and a
        // single-string `aud` pass; without `sub` the client is the caller.
        (
            serde_json::json!({"iss": null, "token_use": null, "aud": AUDIENCE, "sub": null}),
            Ok("bot-client".to_string()),
        ),
    ];
    for (changes, expected) in cases {
        endpoint.answer(opaque, introspected(changes.clone()));
        assert_eq!(id(check(&hydra, opaque, "jp").await), expected, "{changes}");
    }
    // An unknown token is inactive.
    assert_eq!(
        id(check(&hydra, "unknown-opaque", "jp").await),
        unauthorized("Invalid token: token is not active")
    );

    // A JWT is validated locally, never introspected.
    let asked = endpoint.asked();
    let jwt = rsa_a().sign(&claims(serde_json::json!({"scp": ["sekai", "sekai:jp"]})));
    assert!(check(&hydra, &jwt, "jp").await.is_ok());
    let forged = rsa_b().sign(&claims(serde_json::json!({})));
    assert!(check(&hydra, &forged, "jp").await.is_err());
    assert_eq!(endpoint.asked(), asked);

    // The endpoint failing is a 503 (fail closed), never cached.
    *endpoint.status.lock() = 500;
    endpoint.answer(opaque, introspected(serde_json::json!({})));
    let unavailable = refused(
        StatusCode::SERVICE_UNAVAILABLE,
        "Token introspection unavailable",
    );
    assert_eq!(id(check(&hydra, opaque, "jp").await), unavailable);
    *endpoint.status.lock() = 200;
    endpoint.answer(opaque, serde_json::json!("not an object"));
    assert_eq!(id(check(&hydra, opaque, "jp").await), unavailable);
    endpoint.answer(opaque, introspected(serde_json::json!({})));
    assert!(check(&hydra, opaque, "jp").await.is_ok());

    let mut dead = introspecting(issuer.jwks_url(), &dead_url(), Duration::ZERO);
    dead.introspection.as_mut().unwrap().token.clear();
    let dead = HydraAuthenticator::new(dead).unwrap();
    assert_eq!(id(check(&dead, opaque, "jp").await), unavailable);
}

// Without introspection an opaque token is refused as before, unasked.
#[tokio::test]
async fn opaque_tokens_are_refused_without_introspection() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let hydra = hydra(settings(issuer.jwks_url())).await;
    let refusal = id(check(&hydra, "ory_at_abc.def", "jp").await).unwrap_err();
    assert_eq!(refusal.0, StatusCode::UNAUTHORIZED);
    assert!(refusal.1.starts_with("Invalid token: "), "{}", refusal.1);
}

// Answers are cached under the token's digest for `cache_secs`, an active
// one never past its `exp`. Active and inactive answers are kept apart
// (`cache_max_entries` and a tenth of it), each evicting its expired then
// its oldest entries: a flood of unknown tokens never evicts a valid one.
#[tokio::test]
async fn introspection_answers_are_cached_within_bounds() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let endpoint = FakeIntrospection::new().await;
    let settings = introspecting(issuer.jwks_url(), &endpoint.url, Duration::from_secs(60));
    let hydra = hydra(settings).await;
    let introspector = hydra.introspector().unwrap();

    endpoint.answer("a", introspected(serde_json::json!({})));
    for _ in 0..3 {
        assert!(check(&hydra, "a", "jp").await.is_ok());
    }
    assert_eq!(endpoint.asked(), 1, "an active answer is reused");
    // Revoked at the issuer: still accepted while cached.
    endpoint.answer("a", serde_json::json!({"active": false}));
    assert!(check(&hydra, "a", "jp").await.is_ok());
    assert_eq!(endpoint.asked(), 1);

    // An inactive answer is cached too (a refused token does not ask again),
    // in its own cache (two entries here).
    for _ in 0..2 {
        assert!(check(&hydra, "b", "jp").await.is_err());
    }
    assert_eq!(endpoint.asked(), 2);
    assert_eq!(introspector.cached_answers(), (1, 1));

    // A flood of unknown tokens churns the inactive cache only, oldest
    // first; the active answer stays.
    for i in 0..30 {
        assert!(check(&hydra, &format!("garbage-{i}"), "jp").await.is_err());
    }
    assert_eq!(endpoint.asked(), 32);
    assert_eq!(introspector.cached_answers(), (1, 2));
    assert!(check(&hydra, "garbage-29", "jp").await.is_err());
    assert!(check(&hydra, "a", "jp").await.is_ok(), "still cached");
    assert_eq!(endpoint.asked(), 32);
    assert!(check(&hydra, "b", "jp").await.is_err());
    assert_eq!(endpoint.asked(), 33, "the oldest inactive answer went");

    // A full active cache drops its oldest answer: "a" is asked again and
    // the revocation shows.
    for i in 0..20 {
        let token = format!("valid-{i}");
        endpoint.answer(&token, introspected(serde_json::json!({})));
        assert!(check(&hydra, &token, "jp").await.is_ok());
    }
    assert_eq!(introspector.cached_answers().0, 20);
    assert!(
        check(&hydra, "a", "jp").await.is_err(),
        "the revocation shows"
    );
    assert_eq!(endpoint.asked(), 54);
    assert!(check(&hydra, "valid-19", "jp").await.is_ok());
    assert_eq!(endpoint.asked(), 54);

    // An active token about to expire is cached no longer than it lives;
    // one already past its exp (within the leeway) is not cached at all.
    endpoint.answer("d", introspected(serde_json::json!({"exp": now() + 1})));
    assert!(check(&hydra, "d", "jp").await.is_ok());
    endpoint.answer("e", introspected(serde_json::json!({"exp": now() - 10})));
    assert!(check(&hydra, "e", "jp").await.is_ok());
    assert!(check(&hydra, "e", "jp").await.is_ok());
    assert_eq!(endpoint.asked(), 57, "an expired answer is asked again");
    tokio::time::sleep(Duration::from_millis(2100)).await;
    endpoint.answer("d", serde_json::json!({"active": false}));
    assert!(
        check(&hydra, "d", "jp").await.is_err(),
        "expired from the cache"
    );
}

// Concurrent requests with the same uncached token share one call; at most
// `max_concurrent` calls run at once, and a request that cannot get one
// within the queue wait is a 503 (unasked).
#[tokio::test]
async fn introspection_calls_are_shared_and_bounded() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let endpoint = FakeIntrospection::new().await;
    let mut settings = introspecting(issuer.jwks_url(), &endpoint.url, Duration::ZERO);
    settings.introspection.as_mut().unwrap().max_concurrent = 2;
    let hydra = Arc::new(hydra(settings).await);
    *endpoint.delay.lock() = Duration::from_millis(600);

    let concurrently = |tokens: Vec<String>| {
        let hydra = hydra.clone();
        async move {
            let checks = tokens.into_iter().map(|token| {
                let hydra = hydra.clone();
                tokio::spawn(async move { id(check(&hydra, &token, "jp").await) })
            });
            let mut results = Vec::new();
            for check in checks.collect::<Vec<_>>() {
                results.push(check.await.unwrap());
            }
            results
        }
    };

    endpoint.answer("shared", introspected(serde_json::json!({})));
    let results = concurrently(vec!["shared".to_string(); 8]).await;
    assert!(results.iter().all(|r| r.as_deref() == Ok("portal-user")));
    assert_eq!(endpoint.asked(), 1, "one call for the same token");

    // Three distinct tokens, two calls at once: the third waits 300 ms for
    // a call that takes 600 ms, and is refused unasked.
    let tokens: Vec<String> = (0..3).map(|i| format!("t{i}")).collect();
    for token in &tokens {
        endpoint.answer(token, introspected(serde_json::json!({})));
    }
    let results = concurrently(tokens).await;
    let unavailable = refused(
        StatusCode::SERVICE_UNAVAILABLE,
        "Token introspection unavailable",
    );
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 2);
    assert_eq!(results.iter().filter(|r| **r == unavailable).count(), 1);
    assert_eq!(endpoint.asked(), 3);

    // A request that gets a call within the wait is served.
    *endpoint.delay.lock() = Duration::from_millis(100);
    let results = concurrently((0..3).map(|i| format!("t{i}")).collect()).await;
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_eq!(endpoint.asked(), 6);
}

// With `token_prefix` set, an opaque token without it is refused locally;
// a redirect from the endpoint is not followed (the token is not replayed).
#[tokio::test]
async fn foreign_tokens_and_redirects_never_reach_an_endpoint() {
    let issuer = issuer_with(&[rsa_a()]).await;
    let endpoint = FakeIntrospection::new().await;
    let mut settings = introspecting(issuer.jwks_url(), &endpoint.url, Duration::ZERO);
    settings.introspection.as_mut().unwrap().token_prefix = "ory_at_".to_string();
    let hydra = hydra(settings).await;
    assert_eq!(
        id(check(&hydra, "random-garbage", "jp").await),
        refused(
            StatusCode::UNAUTHORIZED,
            "Invalid token: not a JWT nor an opaque token of the issuer"
        )
    );
    assert_eq!(endpoint.asked(), 0);
    endpoint.answer("ory_at_x", introspected(serde_json::json!({})));
    assert!(check(&hydra, "ory_at_x", "jp").await.is_ok());
    assert_eq!(endpoint.asked(), 1);

    let target = endpoint.url.clone();
    let redirector = crate::test_support::serve(axum::Router::new().fallback(move || {
        let target = target.clone();
        async move { (StatusCode::TEMPORARY_REDIRECT, [("location", target)]) }
    }))
    .await;
    let redirected = hydra_with_endpoint(issuer.jwks_url(), &format!("{redirector}/introspect"));
    assert_eq!(
        id(check(&redirected, "ory_at_x", "jp").await),
        refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "Token introspection unavailable"
        )
    );
    assert_eq!(endpoint.asked(), 1, "the redirect was not followed");
}

// Opaque-token verdicts are counted like a JWT's, each refusal under a
// bounded reason (`haruki_sekai_auth_requests_total`).
#[tokio::test]
async fn introspection_verdicts_are_counted_with_bounded_reasons() {
    use crate::telemetry::{names, testing};
    let capture = testing::capture();
    let issuer = issuer_with(&[rsa_a()]).await;
    let endpoint = FakeIntrospection::new().await;
    let mut settings = introspecting(issuer.jwks_url(), &endpoint.url, Duration::ZERO);
    settings.introspection.as_mut().unwrap().token_prefix = "ory_at_".to_string();
    let auth = Auth::new(None, Some(hydra(settings).await));
    endpoint.answer("ory_at_ok", introspected(serde_json::json!({})));
    endpoint.answer(
        "ory_at_old",
        introspected(serde_json::json!({"exp": now() - 600})),
    );
    let bearer = |token: &str| format!("Bearer {token}");
    assert_eq!(
        authorize(&auth, None, Some(&bearer("ory_at_ok"))).await,
        Ok("portal-user".to_string())
    );
    for token in ["ory_at_revoked", "ory_at_old", "foreign"] {
        assert!(authorize(&auth, None, Some(&bearer(token))).await.is_err());
    }
    *endpoint.status.lock() = 502;
    assert!(authorize(&auth, None, Some(&bearer("ory_at_ok")))
        .await
        .is_err());
    for (result, reason, count) in [
        ("accepted", "ok", 1),
        ("rejected", "inactive_token", 1),
        ("rejected", "expired", 1),
        ("rejected", "invalid_token", 1),
        ("rejected", "introspection_unavailable", 1),
    ] {
        assert_eq!(
            capture.counter(
                names::AUTH_REQUESTS,
                &[("method", "hydra"), ("result", result), ("reason", reason)]
            ),
            count,
            "{reason}"
        );
    }
}

fn hydra_with_endpoint(jwks_url: String, endpoint: &str) -> HydraAuthenticator {
    HydraAuthenticator::new(introspecting(jwks_url, endpoint, Duration::ZERO)).unwrap()
}
