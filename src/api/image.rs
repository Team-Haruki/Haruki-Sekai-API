use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use regex::Regex;

use crate::client::protocol;
use crate::config::ServerRegion;
use crate::error::AppError;
use crate::upstream::ImageKind;
use crate::AppState;

/// Map an upstream image-fetch error to a client response: a 404 from the game
/// server means the image does not exist and is propagated as 404; everything
/// else uses the error's own status mapping (upstream faults surface as 502).
/// Always emits the standard JSON error body.
fn image_error_response(context: &str, e: AppError) -> Response {
    let (status, message) = match e {
        AppError::Unknown { status: 404, .. } => {
            (StatusCode::NOT_FOUND, format!("{}: not found", context))
        }
        other => (other.status_code(), format!("{}: {}", context, other)),
    };
    let body = crate::error::ApiErrorResponse {
        result: "failed",
        status: status.as_u16(),
        message,
    };
    match sonic_rs::to_string(&body) {
        Ok(json) => (status, [("content-type", "application/json")], json).into_response(),
        // Keep the HTTP status consistent with the fallback body's status field.
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [("content-type", "application/json")],
            r#"{"result":"failed","status":500,"message":"Internal error"}"#.to_string(),
        )
            .into_response(),
    }
}

/// The path parameter format of a MySekai photo of `kind`, and the refusal
/// of a path that does not match it; `None` for a kind that is not a photo
/// (`Protocol::mysekai_photo` never returns one). Every kind is named, so a
/// new photo kind cannot fall through to another family's format.
fn mysekai_photo_format(kind: ImageKind) -> Option<(&'static Regex, &'static str)> {
    static HEX64: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static DIGITS: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    match kind {
        ImageKind::CpMysekai => Some((
            HEX64.get_or_init(|| Regex::new(r"^[a-f0-9]{64}$").unwrap()),
            "Invalid path format for colorful palette servers (expected 64-char hex)",
        )),
        ImageKind::NuverseMysekai => Some((
            DIGITS.get_or_init(|| Regex::new(r"^\d+$").unwrap()),
            "Invalid path format for nuverse servers (expected numeric user_id and index)",
        )),
        ImageKind::CpProfileCardThumbnail
        | ImageKind::CpMusicScore
        | ImageKind::CpHousingThumbnail
        | ImageKind::NuverseHousingThumbnail => None,
    }
}

pub async fn get_mysekai_image(
    State(state): State<std::sync::Arc<AppState>>,
    Path((server, param1, param2)): Path<(String, String, String)>,
) -> Response {
    let region: ServerRegion = match server.parse() {
        Ok(r) => r,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("Invalid server: {}", server),
            )
                .into_response();
        }
    };
    let Some(router) = state.routers.get(&region) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Server not initialized").into_response();
    };
    // The photo's path parameters follow how the region's protocol reads
    // it: two content hashes on the CP API host, a Nuverse user id and index.
    let kind = protocol::for_region(region).mysekai_photo();
    let Some((format, invalid_message)) = mysekai_photo_format(kind) else {
        return image_error_response(
            "Fetch image failed",
            AppError::Internal(format!("{kind:?} is not a MySekai photo")),
        );
    };
    if !format.is_match(&param1) || !format.is_match(&param2) {
        return (StatusCode::BAD_REQUEST, invalid_message).into_response();
    }
    let image_result = router.get_image(kind, &param1, &param2).await;
    match image_result {
        Ok(bytes) => (StatusCode::OK, [("content-type", "image/png")], bytes).into_response(),
        Err(e) => image_error_response("Fetch image failed", e),
    }
}

pub async fn get_mysekai_housing_thumbnail(
    State(state): State<std::sync::Arc<AppState>>,
    Path((server, param1, param2)): Path<(String, String, String)>,
) -> Response {
    let region: ServerRegion = match server.parse() {
        Ok(r) => r,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("Invalid server: {}", server),
            )
                .into_response();
        }
    };
    let Some(router) = state.routers.get(&region) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Server not initialized").into_response();
    };
    static HEX64: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static UUID36: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let hex64 = HEX64.get_or_init(|| Regex::new(r"^[a-f0-9]{64}$").unwrap());
    let uuid36 = UUID36.get_or_init(|| {
        Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
            .unwrap()
    });
    if !hex64.is_match(&param1) || !uuid36.is_match(&param2) {
        return (
            StatusCode::BAD_REQUEST,
            "Invalid path format for MySekai housing thumbnail",
        )
            .into_response();
    }
    match router
        .get_public_image(
            protocol::for_region(region).housing_thumbnail(),
            &param1,
            &param2,
        )
        .await
    {
        Ok(bytes) => (StatusCode::OK, [("content-type", "image/png")], bytes).into_response(),
        Err(e) => image_error_response("Fetch MySekai housing thumbnail failed", e),
    }
}

pub async fn get_custom_profile_card_thumbnail(
    State(state): State<std::sync::Arc<AppState>>,
    Path((server, param1, param2)): Path<(String, String, String)>,
) -> Response {
    let region: ServerRegion = match server.parse() {
        Ok(r) => r,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("Invalid server: {}", server),
            )
                .into_response();
        }
    };
    let Some(kind) = protocol::for_region(region).profile_card_thumbnail() else {
        return (
            StatusCode::BAD_REQUEST,
            "Custom profile card thumbnails are only supported for colorful palette servers",
        )
            .into_response();
    };
    let Some(router) = state.routers.get(&region) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Server not initialized").into_response();
    };
    static HEX64: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static UUID36: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let hex64 = HEX64.get_or_init(|| Regex::new(r"^[a-f0-9]{64}$").unwrap());
    let uuid36 = UUID36.get_or_init(|| {
        Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
            .unwrap()
    });
    if !hex64.is_match(&param1) || !uuid36.is_match(&param2) {
        return (
            StatusCode::BAD_REQUEST,
            "Invalid path format for custom profile card thumbnail",
        )
            .into_response();
    }
    match router.get_public_image(kind, &param1, &param2).await {
        Ok(bytes) => (StatusCode::OK, [("content-type", "image/png")], bytes).into_response(),
        Err(e) => image_error_response("Fetch image failed", e),
    }
}

pub async fn get_custom_music_score(
    State(state): State<std::sync::Arc<AppState>>,
    Path((server, param1, param2)): Path<(String, String, String)>,
) -> Response {
    let region: ServerRegion = match server.parse() {
        Ok(r) => r,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("Invalid server: {}", server),
            )
                .into_response();
        }
    };
    let Some(kind) = protocol::for_region(region).music_score() else {
        return (
            StatusCode::BAD_REQUEST,
            "Custom music scores are only supported for colorful palette servers",
        )
            .into_response();
    };
    let Some(router) = state.routers.get(&region) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Server not initialized").into_response();
    };
    static HEX64: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let hex64 = HEX64.get_or_init(|| Regex::new(r"^[a-f0-9]{64}$").unwrap());
    if !hex64.is_match(&param1) || !hex64.is_match(&param2) {
        return (
            StatusCode::BAD_REQUEST,
            "Invalid path format for custom music score",
        )
            .into_response();
    }
    match router.get_public_image(kind, &param1, &param2).await {
        Ok(bytes) => (
            StatusCode::OK,
            [("content-type", "application/octet-stream")],
            bytes,
        )
            .into_response(),
        Err(e) => image_error_response("Fetch custom music score failed", e),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::extract::{Path, State};
    use axum::http::Response as AxumResponse;
    use axum::Router;

    use super::*;
    use crate::config::{Config, UpstreamConfig};
    use crate::upstream::{build_internal_http_client, InternalApiResponse, RegionRouter};
    use crate::RequestCoalescer;

    #[derive(Clone)]
    struct Reply {
        content_type: &'static str,
        body: Vec<u8>,
    }

    async fn handler(State(reply): State<Reply>) -> AxumResponse<Body> {
        AxumResponse::builder()
            .header("content-type", reply.content_type)
            .body(Body::from(reply.body))
            .unwrap()
    }

    async fn test_state(
        reply: Reply,
        region: ServerRegion,
    ) -> (Arc<AppState>, tokio::task::JoinHandle<()>) {
        let app = Router::new().fallback(handler).with_state(reply);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let upstream = UpstreamConfig {
            url: format!("http://{address}"),
            token: String::new(),
            priority: 0,
            name: "image".to_string(),
        };
        let router = RegionRouter::new(
            region,
            None,
            &[upstream],
            build_internal_http_client().unwrap(),
        )
        .unwrap();
        let config: Config = serde_yaml::from_str("backend: {}").unwrap();
        let state = AppState {
            config,
            clients: HashMap::new(),
            routers: HashMap::from([(region, Arc::new(router))]),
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
        };
        (Arc::new(state), server)
    }

    // Every region's photo kind has a format, and only the photo kinds do:
    // a kind is never checked against another family's format.
    #[test]
    fn every_mysekai_photo_kind_has_its_own_format() {
        for region in ServerRegion::ALL {
            let kind = protocol::for_region(region).mysekai_photo();
            let (format, message) = mysekai_photo_format(kind).expect("a photo kind");
            let hex = "a".repeat(64);
            let (accepted, refused) = match kind {
                ImageKind::NuverseMysekai => ("12345", hex.as_str()),
                _ => (hex.as_str(), "12345"),
            };
            assert!(format.is_match(accepted), "{region:?}");
            assert!(!format.is_match(refused), "{region:?}");
            assert!(message.starts_with("Invalid path format"));
        }
        for kind in [
            ImageKind::CpProfileCardThumbnail,
            ImageKind::CpMusicScore,
            ImageKind::CpHousingThumbnail,
            ImageKind::NuverseHousingThumbnail,
        ] {
            assert!(mysekai_photo_format(kind).is_none(), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn housing_thumbnails_work_for_all_five_regions() {
        for region in ServerRegion::ALL {
            let (state, server) = test_state(
                Reply {
                    content_type: "image/png",
                    body: vec![1, 2, 3],
                },
                region,
            )
            .await;
            let response = get_mysekai_housing_thumbnail(
                State(state.clone()),
                Path((
                    region.as_str().to_string(),
                    "a".repeat(64),
                    "12345678-1234-1234-1234-123456789abc".to_string(),
                )),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .to_vec(),
                vec![1, 2, 3]
            );
            let invalid = get_mysekai_housing_thumbnail(
                State(state),
                Path((
                    region.as_str().to_string(),
                    "bad".to_string(),
                    "bad".to_string(),
                )),
            )
            .await;
            assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
            server.abort();
        }
    }

    // The public CP image routes fetch through a bot account's game session
    // with no caller auth. A burst for one image is one game fetch, a repeat
    // of a content-hashed one within the window none; responses are
    // byte-identical. The
    // authenticated mysekai route is left as it was.
    #[tokio::test]
    async fn public_image_routes_share_one_fetch_per_image() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = Router::new().fallback({
            let hits = hits.clone();
            move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    AxumResponse::builder()
                        .header("content-type", "application/octet-stream")
                        .body(Body::from(vec![9u8, 8, 7]))
                        .unwrap()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let router = RegionRouter::new(
            ServerRegion::Jp,
            None,
            &[UpstreamConfig {
                url: format!("http://{address}"),
                token: String::new(),
                priority: 0,
                name: "image".to_string(),
            }],
            build_internal_http_client().unwrap(),
        )
        .unwrap();
        let mut state = crate::test_support::app_state("backend: {}");
        state.routers = HashMap::from([(ServerRegion::Jp, Arc::new(router))]);
        let state = Arc::new(state);
        let score = |p1: &str| {
            get_custom_music_score(
                State(state.clone()),
                Path(("jp".to_string(), p1.repeat(64), "b".repeat(64))),
            )
        };
        let responses = futures::future::join_all((0..8).map(|_| score("a"))).await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        for response in responses.into_iter().chain([score("a").await]) {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()["content-type"],
                "application/octet-stream"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), [9, 8, 7]);
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Another image is its own fetch.
        assert_eq!(score("c").await.status(), StatusCode::OK);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        // The authenticated route keeps fetching every time.
        for _ in 0..2 {
            get_mysekai_image(
                State(state.clone()),
                Path(("jp".to_string(), "d".repeat(64), "e".repeat(64))),
            )
            .await;
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 4);
        // Thumbnails are keyed by an object id that may survive an edit: a
        // burst shares a fetch, but nothing is served from memory later.
        let uuid = "12345678-1234-1234-1234-123456789abc";
        let card = || {
            get_custom_profile_card_thumbnail(
                State(state.clone()),
                Path(("jp".to_string(), "f".repeat(64), uuid.to_string())),
            )
        };
        let housing = || {
            get_mysekai_housing_thumbnail(
                State(state.clone()),
                Path(("jp".to_string(), "f".repeat(64), uuid.to_string())),
            )
        };
        let burst = futures::future::join_all((0..4).map(|_| card())).await;
        assert!(burst.iter().all(|r| r.status() == StatusCode::OK));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 5);
        assert_eq!(card().await.status(), StatusCode::OK);
        assert_eq!(housing().await.status(), StatusCode::OK);
        assert_eq!(housing().await.status(), StatusCode::OK);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 8);
        server.abort();
    }

    #[tokio::test]
    async fn validates_regions_paths_and_feature_support() {
        let (state, server) = test_state(
            Reply {
                content_type: "image/png",
                body: vec![1],
            },
            ServerRegion::Jp,
        )
        .await;
        let invalid = get_mysekai_image(
            State(state.clone()),
            Path(("bad".to_string(), "a".to_string(), "b".to_string())),
        )
        .await;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        let missing = get_mysekai_image(
            State(state.clone()),
            Path(("en".to_string(), "a".to_string(), "b".to_string())),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::SERVICE_UNAVAILABLE);
        let malformed = get_mysekai_image(
            State(state.clone()),
            Path(("jp".to_string(), "a".to_string(), "b".to_string())),
        )
        .await;
        assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);

        for response in [
            get_custom_profile_card_thumbnail(
                State(state.clone()),
                Path(("tw".to_string(), "a".to_string(), "b".to_string())),
            )
            .await,
            get_custom_music_score(
                State(state.clone()),
                Path(("tw".to_string(), "a".to_string(), "b".to_string())),
            )
            .await,
        ] {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        let malformed_housing = get_mysekai_housing_thumbnail(
            State(state.clone()),
            Path(("jp".to_string(), "a".to_string(), "b".to_string())),
        )
        .await;
        assert_eq!(malformed_housing.status(), StatusCode::BAD_REQUEST);
        let malformed_profile = get_custom_profile_card_thumbnail(
            State(state.clone()),
            Path(("jp".to_string(), "a".to_string(), "b".to_string())),
        )
        .await;
        assert_eq!(malformed_profile.status(), StatusCode::BAD_REQUEST);
        let malformed_score = get_custom_music_score(
            State(state.clone()),
            Path(("jp".to_string(), "a".to_string(), "b".to_string())),
        )
        .await;
        assert_eq!(malformed_score.status(), StatusCode::BAD_REQUEST);
        server.abort();
    }

    #[tokio::test]
    async fn returns_successful_images_for_every_route() {
        let (state, server) = test_state(
            Reply {
                content_type: "image/png",
                body: vec![1, 2, 3],
            },
            ServerRegion::Jp,
        )
        .await;
        let hex = "a".repeat(64);
        let uuid = "12345678-1234-1234-1234-123456789abc".to_string();
        for response in [
            get_mysekai_image(
                State(state.clone()),
                Path(("jp".to_string(), hex.clone(), hex.clone())),
            )
            .await,
            get_mysekai_housing_thumbnail(
                State(state.clone()),
                Path(("jp".to_string(), hex.clone(), uuid.clone())),
            )
            .await,
            get_custom_profile_card_thumbnail(
                State(state.clone()),
                Path(("jp".to_string(), hex.clone(), uuid)),
            )
            .await,
            get_custom_music_score(
                State(state.clone()),
                Path(("jp".to_string(), hex.clone(), hex)),
            )
            .await,
        ] {
            assert_eq!(response.status(), StatusCode::OK);
        }
        server.abort();

        let (tw_state, tw_server) = test_state(
            Reply {
                content_type: "image/png",
                body: vec![4],
            },
            ServerRegion::Tw,
        )
        .await;
        let response = get_mysekai_image(
            State(tw_state),
            Path(("tw".to_string(), "123".to_string(), "4".to_string())),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        tw_server.abort();
    }

    #[tokio::test]
    async fn maps_remote_image_errors_to_json_statuses() {
        let envelope = InternalApiResponse {
            ok: false,
            status: Some(404),
            data: None,
            kind: Some("unknown".to_string()),
            message: Some("missing".to_string()),
        };
        let (state, server) = test_state(
            Reply {
                content_type: "application/json",
                body: serde_json::to_vec(&envelope).unwrap(),
            },
            ServerRegion::Jp,
        )
        .await;
        let hex = "b".repeat(64);
        let response =
            get_mysekai_image(State(state), Path(("jp".to_string(), hex.clone(), hex))).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        server.abort();

        let response = image_error_response("context", AppError::NetworkError("down".to_string()));
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }
}
