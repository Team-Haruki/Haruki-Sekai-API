//! Who may call which `/internal` endpoint.
//!
//! Each endpoint needs one [`Capability`] ([`crate::paths::ENDPOINTS`]). A
//! node accepts, for a capability, its own token from
//! `backend.internal_tokens.<capability>` and the legacy
//! `backend.internal_token`, which keeps granting every capability so that
//! existing deployments work unchanged. A capability with neither configured
//! is disabled: its endpoints answer 404, indistinguishable from an unknown
//! route. A missing or wrong bearer is 401. Both answers have empty bodies.
//!
//! [`RequireCapability`] enforces this as a tower layer on the routes, so it
//! runs before a handler extracts (and parses) the request body.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

/// What a caller may do on a node. The `snake_case` names are the keys of
/// `backend.internal_tokens`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    /// Run game calls on this node's accounts: `sekai-api`, `sekai-image`,
    /// `login-probe`, `game-stream` (held by region routers and by
    /// remote-account master producers).
    GameRelay,
    /// Replace a region's pushed account set: `POST /internal/accounts`
    /// (held by the master node pushing to standbys).
    AccountPush,
    /// Set a region's app identity: `POST /internal/app-identity` (held by
    /// sekai-apphash and the registry).
    AppIdentity,
    /// Read master data: `GET /internal/master/{server}/{version,bundle,manifest}`
    /// (held by syncers and the registry).
    MasterRead,
    /// Trigger a master sync: `POST /internal/master-updated` (held by the
    /// region's owner).
    MasterNotify,
    /// Inspect and switch egress routes: `GET`/`PUT /internal/egress`
    /// (held by operators).
    EgressAdmin,
    /// Scrape `GET /metrics` (held by Prometheus).
    Metrics,
}

impl Capability {
    pub const ALL: [Capability; 7] = [
        Capability::GameRelay,
        Capability::AccountPush,
        Capability::AppIdentity,
        Capability::MasterRead,
        Capability::MasterNotify,
        Capability::EgressAdmin,
        Capability::Metrics,
    ];

    /// The config key under `backend.internal_tokens`.
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::GameRelay => "game_relay",
            Capability::AccountPush => "account_push",
            Capability::AppIdentity => "app_identity",
            Capability::MasterRead => "master_read",
            Capability::MasterNotify => "master_notify",
            Capability::EgressAdmin => "egress_admin",
            Capability::Metrics => "metrics",
        }
    }
}

/// `backend.internal_tokens`: one optional token per capability. Empty (the
/// default) means only the legacy `backend.internal_token` grants it.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct CapabilityTokens {
    pub game_relay: String,
    pub account_push: String,
    pub app_identity: String,
    pub master_read: String,
    pub master_notify: String,
    pub egress_admin: String,
    pub metrics: String,
}

impl CapabilityTokens {
    pub fn get(&self, capability: Capability) -> &str {
        match capability {
            Capability::GameRelay => &self.game_relay,
            Capability::AccountPush => &self.account_push,
            Capability::AppIdentity => &self.app_identity,
            Capability::MasterRead => &self.master_read,
            Capability::MasterNotify => &self.master_notify,
            Capability::EgressAdmin => &self.egress_admin,
            Capability::Metrics => &self.metrics,
        }
    }

    /// The capabilities that have their own token.
    pub fn configured(&self) -> Vec<Capability> {
        Capability::ALL
            .into_iter()
            .filter(|c| !self.get(*c).is_empty())
            .collect()
    }
}

/// Never prints a token, only which capabilities have one.
impl std::fmt::Debug for CapabilityTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let configured: Vec<&str> = self.configured().into_iter().map(|c| c.as_str()).collect();
        f.debug_struct("CapabilityTokens")
            .field("configured", &configured)
            .finish()
    }
}

/// The tokens a node accepts on its `/internal` endpoints.
#[derive(Clone, Default)]
pub struct InternalAuth {
    legacy: String,
    tokens: CapabilityTokens,
}

impl std::fmt::Debug for InternalAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InternalAuth")
            .field("legacy", &!self.legacy.is_empty())
            .field("tokens", &self.tokens)
            .finish()
    }
}

impl InternalAuth {
    /// `legacy` is `backend.internal_token` (every capability), `tokens`
    /// `backend.internal_tokens`.
    pub fn new(legacy: &str, tokens: &CapabilityTokens) -> Self {
        Self {
            legacy: legacy.to_string(),
            tokens: tokens.clone(),
        }
    }

    /// The tokens that grant `capability`: its own, then the legacy one.
    /// Empty when the capability is disabled.
    pub fn accepted(&self, capability: Capability) -> Vec<&str> {
        [self.tokens.get(capability), self.legacy.as_str()]
            .into_iter()
            .filter(|t| !t.is_empty())
            .collect()
    }

    pub fn enabled(&self, capability: Capability) -> bool {
        !self.accepted(capability).is_empty()
    }

    /// Whether the legacy all-capability token is set.
    pub fn has_legacy(&self) -> bool {
        !self.legacy.is_empty()
    }

    /// `Ok` when `headers` carry a bearer that grants `capability`; else the
    /// status to answer: 404 when the capability is disabled, 401 otherwise.
    pub fn check(&self, capability: Capability, headers: &HeaderMap) -> Result<(), StatusCode> {
        let accepted = self.accepted(capability);
        if accepted.is_empty() {
            return Err(StatusCode::NOT_FOUND);
        }
        let Some(presented) = bearer(headers) else {
            return Err(StatusCode::UNAUTHORIZED);
        };
        // Compare against every accepted token without stopping at a match,
        // so timing does not tell which one (or whether the first) matched.
        let granted = accepted.iter().fold(false, |hit, token| {
            sekai_core::secret::token_matches(presented, token) | hit
        });
        if granted {
            Ok(())
        } else {
            Err(StatusCode::UNAUTHORIZED)
        }
    }
}

/// The token of an `Authorization: Bearer <token>` header.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

/// Tower layer admitting only requests whose bearer grants `capability`
/// ([`InternalAuth::check`]); others get an empty 404 or 401 without
/// reaching the inner service, so no body is read or parsed for them.
#[derive(Clone)]
pub struct RequireCapability {
    auth: Arc<InternalAuth>,
    capability: Capability,
}

impl RequireCapability {
    pub fn new(auth: Arc<InternalAuth>, capability: Capability) -> Self {
        Self { auth, capability }
    }
}

impl<S> tower::Layer<S> for RequireCapability {
    type Service = RequireCapabilityService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RequireCapabilityService {
            inner,
            auth: self.auth.clone(),
            capability: self.capability,
        }
    }
}

/// The service [`RequireCapability`] wraps a route in.
#[derive(Clone)]
pub struct RequireCapabilityService<S> {
    inner: S,
    auth: Arc<InternalAuth>,
    capability: Capability,
}

impl<S> tower::Service<Request> for RequireCapabilityService<S>
where
    S: tower::Service<Request, Response = Response, Error = Infallible> + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        match self.auth.check(self.capability, request.headers()) {
            Ok(()) => Box::pin(self.inner.call(request)),
            Err(status) => Box::pin(std::future::ready(Ok(status.into_response()))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::post;
    use axum::Router;
    use tower::ServiceExt;

    fn headers(auth: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(auth) = auth {
            headers.insert("authorization", auth.parse().unwrap());
        }
        headers
    }

    #[test]
    fn legacy_token_grants_every_capability() {
        let auth = InternalAuth::new("legacy", &CapabilityTokens::default());
        for capability in Capability::ALL {
            assert_eq!(
                auth.check(capability, &headers(Some("Bearer legacy"))),
                Ok(())
            );
            assert_eq!(
                auth.check(capability, &headers(Some("Bearer other"))),
                Err(StatusCode::UNAUTHORIZED)
            );
            assert_eq!(
                auth.check(capability, &headers(None)),
                Err(StatusCode::UNAUTHORIZED)
            );
            assert_eq!(
                auth.check(capability, &headers(Some("legacy"))),
                Err(StatusCode::UNAUTHORIZED),
                "the Bearer scheme is required"
            );
        }
    }

    #[test]
    fn capability_tokens_grant_only_their_capability() {
        let tokens = CapabilityTokens {
            game_relay: "relay".to_string(),
            egress_admin: "egress".to_string(),
            ..Default::default()
        };
        // No legacy token: other capabilities are disabled (404).
        let auth = InternalAuth::new("", &tokens);
        assert_eq!(
            auth.check(Capability::GameRelay, &headers(Some("Bearer relay"))),
            Ok(())
        );
        assert_eq!(
            auth.check(Capability::EgressAdmin, &headers(Some("Bearer relay"))),
            Err(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            auth.check(Capability::AccountPush, &headers(Some("Bearer relay"))),
            Err(StatusCode::NOT_FOUND)
        );
        assert!(!auth.enabled(Capability::Metrics));

        // With the legacy token both are accepted during the transition.
        let auth = InternalAuth::new("legacy", &tokens);
        for token in ["Bearer relay", "Bearer legacy"] {
            assert_eq!(
                auth.check(Capability::GameRelay, &headers(Some(token))),
                Ok(())
            );
        }
        assert_eq!(
            auth.check(Capability::AccountPush, &headers(Some("Bearer relay"))),
            Err(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(auth.accepted(Capability::GameRelay), ["relay", "legacy"]);
        assert_eq!(auth.accepted(Capability::AccountPush), ["legacy"]);
    }

    #[test]
    fn nothing_configured_is_404_everywhere() {
        let auth = InternalAuth::default();
        for capability in Capability::ALL {
            assert_eq!(
                auth.check(capability, &headers(Some("Bearer "))),
                Err(StatusCode::NOT_FOUND)
            );
        }
    }

    #[test]
    fn debug_output_never_contains_a_token() {
        let tokens = CapabilityTokens {
            metrics: "metrics-secret".to_string(),
            ..Default::default()
        };
        let printed = format!("{:?}", InternalAuth::new("legacy-secret", &tokens));
        assert!(!printed.contains("secret"), "{printed}");
        assert!(printed.contains("metrics"), "{printed}");
    }

    #[test]
    fn tokens_parse_from_config_with_defaults() {
        let tokens: CapabilityTokens =
            serde_json::from_str(r#"{"master_read":"r","unknown_key":"x"}"#).unwrap();
        assert_eq!(tokens.configured(), [Capability::MasterRead]);
        assert!(tokens.get(Capability::GameRelay).is_empty());
    }

    // The layer answers before the handler's extractor sees the body: an
    // unauthorized request with a malformed body is 401, not a 4xx from the
    // JSON extractor, and the handler never runs.
    #[tokio::test]
    async fn layer_rejects_before_body_extraction() {
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = ran.clone();
        let auth = Arc::new(InternalAuth::new("secret", &CapabilityTokens::default()));
        let app = Router::new()
            .route(
                "/internal/x",
                post(move |axum::Json(_): axum::Json<serde_json::Value>| {
                    let seen = seen.clone();
                    async move {
                        seen.store(true, std::sync::atomic::Ordering::SeqCst);
                        "ran"
                    }
                }),
            )
            .route_layer(RequireCapability::new(auth, Capability::GameRelay));
        let send = |auth: Option<&'static str>, body: &'static str| {
            let app = app.clone();
            async move {
                let mut request =
                    Request::post("/internal/x").header("content-type", "application/json");
                if let Some(auth) = auth {
                    request = request.header("authorization", auth);
                }
                let response = app
                    .oneshot(request.body(Body::from(body)).unwrap())
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (status, bytes)
            }
        };
        let (status, body) = send(None, "{not json").await;
        assert_eq!((status, body.len()), (StatusCode::UNAUTHORIZED, 0));
        let (status, _) = send(Some("Bearer wrong"), "{not json").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        // Authorized: the extractor runs (and rejects the malformed body).
        let (status, _) = send(Some("Bearer secret"), "{not json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, body) = send(Some("Bearer secret"), "{}").await;
        assert_eq!((status, &body[..]), (StatusCode::OK, &b"ran"[..]));
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
    }
}
