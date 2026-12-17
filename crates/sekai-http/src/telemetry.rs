//! The Prometheus recorder and the token-gated `GET /metrics` route every
//! serving binary shares. Metric names and their emit helpers stay with the
//! code that emits them; this module only installs and renders.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};

/// How often the recorder drains histogram samples into its buckets.
pub const UPKEEP_INTERVAL: Duration = Duration::from_secs(5);

static HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

fn builder(buckets: &[(&str, &[f64])]) -> PrometheusBuilder {
    let mut builder = PrometheusBuilder::new();
    for (name, buckets) in buckets {
        builder = builder
            .set_buckets_for_metric(Matcher::Full(name.to_string()), buckets)
            .expect("bucket lists are non-empty");
    }
    builder
}

/// Install the process-wide Prometheus recorder (once; later calls return the
/// same handle and ignore `buckets`) and start its upkeep task. Needs a Tokio
/// runtime. `buckets` names the histograms that get explicit buckets; the
/// others render as summaries.
pub fn install(buckets: &[(&str, &[f64])]) -> PrometheusHandle {
    HANDLE
        .get_or_init(|| {
            let recorder = builder(buckets).build_recorder();
            let handle = recorder.handle();
            if metrics::set_global_recorder(recorder).is_err() {
                tracing::warn!("A metrics recorder was already installed; /metrics stays empty");
            }
            let upkeep = handle.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(UPKEEP_INTERVAL);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    upkeep.run_upkeep();
                }
            });
            handle
        })
        .clone()
}

/// The `/metrics` token: `primary` (`backend.internal_token`) when set, else
/// the role's own admin token. Empty means `/metrics` answers 404.
pub fn metrics_token(primary: &str, fallback: &str) -> String {
    if primary.is_empty() {
        fallback.to_string()
    } else {
        primary.to_string()
    }
}

/// Called before each render to set gauges whose value is a snapshot of
/// state (gate timers, breaker cooldowns) rather than an event.
pub type Refresh = Arc<dyn Fn() + Send + Sync>;

/// `GET /metrics`, gated like `/internal`: 404 without a token, 401 unless
/// `Authorization: Bearer <token>` matches (constant time). Renders the
/// installed recorder; an empty body when none is installed.
pub fn router(token: String, refresh: Option<Refresh>) -> Router {
    router_any(vec![token], refresh)
}

/// [`router`] accepting any of `tokens` (a capability token and the legacy
/// one). Empty entries are ignored; none left means 404.
pub fn router_any(tokens: Vec<String>, refresh: Option<Refresh>) -> Router {
    let tokens: Arc<[String]> = tokens.into_iter().filter(|t| !t.is_empty()).collect();
    Router::new().route(
        "/metrics",
        get(move |headers: HeaderMap| {
            let tokens = tokens.clone();
            let refresh = refresh.clone();
            async move { render(&tokens, refresh.as_deref(), &headers) }
        }),
    )
}

fn render(
    tokens: &[String],
    refresh: Option<&(dyn Fn() + Send + Sync)>,
    headers: &HeaderMap,
) -> Response {
    if tokens.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let authorized = presented.is_some_and(|p| {
        // Every token is compared (no early exit), so timing does not tell
        // which one matched.
        tokens
            .iter()
            .fold(false, |hit, token| token_matches(p, token) | hit)
    });
    if !authorized {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(refresh) = refresh {
        refresh();
    }
    let body = HANDLE
        .get()
        .map(PrometheusHandle::render)
        .unwrap_or_default();
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// Constant-time token comparison ([`sekai_core::secret::token_matches`]).
pub use sekai_core::secret::token_matches;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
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
    async fn metrics_route_is_gated_and_renders_the_recorder() {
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

        let histogram: &[f64] = &[1.0, 2.0];
        let handle = install(&[("sekai_http_test_seconds", histogram)]);
        metrics::counter!("sekai_http_test_metric_total").increment(1);
        metrics::histogram!("sekai_http_test_seconds").record(1.5);
        handle.run_upkeep();
        let (status, body, headers) = get(app, Some("Bearer secret")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain; version=0.0.4"));
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(refreshed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(body.contains("sekai_http_test_metric_total 1"), "{body}");
        assert!(
            body.contains("sekai_http_test_seconds_bucket{le=\"2\"} 1"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn metrics_route_accepts_any_configured_token() {
        let app = router_any(
            vec![String::new(), "cap".to_string(), "legacy".to_string()],
            None,
        );
        for auth in ["Bearer cap", "Bearer legacy"] {
            assert_eq!(get(app.clone(), Some(auth)).await.0, StatusCode::OK);
        }
        for auth in [None, Some("Bearer "), Some("Bearer other")] {
            assert_eq!(get(app.clone(), auth).await.0, StatusCode::UNAUTHORIZED);
        }
        let none = router_any(vec![String::new()], None);
        assert_eq!(get(none, Some("Bearer ")).await.0, StatusCode::NOT_FOUND);
    }

    #[test]
    fn metrics_token_prefers_the_primary_token() {
        assert_eq!(metrics_token("internal", "admin"), "internal");
        assert_eq!(metrics_token("", "admin"), "admin");
        assert_eq!(metrics_token("", ""), "");
        assert!(token_matches("abc", "abc"));
        assert!(!token_matches("abc", "abd"));
        assert!(!token_matches("ab", "abc"));
    }
}
