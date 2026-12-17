//! `InternalClient` against a stand-in peer: what it sends (path, bearer,
//! protocol header, body) and how it reads every response shape.

use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use sekai_internal::{
    AccountPushRequest, AppIdentityRequest, CallError, GameStreamRequest, GateReason, ImageKind,
    InternalApiRequest, InternalClient, InternalImageRequest, RemoteError, GATE_HEADER,
};

/// What the stand-in received: path, Authorization, protocol header, body.
type Seen = Arc<std::sync::Mutex<Vec<(String, Option<String>, Option<String>, String)>>>;

/// Serve `reply(path)` for every request; returns the base URL and the log.
async fn peer(reply: fn(&str) -> Response) -> (String, Seen) {
    let seen: Seen = Arc::default();
    let record = seen.clone();
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: String| {
        let record = record.clone();
        async move {
            let header = |name: &str| headers.get(name).map(|v| v.to_str().unwrap().to_string());
            record.lock().unwrap().push((
                uri.path().to_string(),
                header("authorization"),
                header(sekai_internal::PROTO_HEADER),
                body,
            ));
            reply(uri.path())
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), seen)
}

fn json(body: &'static str) -> Response {
    ([("content-type", "application/json")], body).into_response()
}

fn client(url: &str, token: &str) -> InternalClient {
    InternalClient::new(reqwest::Client::new(), &format!("{url}/"), token)
}

#[tokio::test]
async fn requests_carry_path_bearer_and_protocol_header() {
    let (url, seen) = peer(|_| json(r#"{"ok":true,"status":201,"data":{"b":1,"a":2}}"#)).await;
    let request = InternalApiRequest {
        server: "jp".to_string(),
        method: "GET".to_string(),
        path: "/system".to_string(),
        params: None,
        body: None,
    };
    let (data, status) = client(&url, "secret").sekai_api(&request).await.unwrap();
    assert_eq!(status, 201);
    // The game's key order survives.
    assert_eq!(serde_json::to_string(&data).unwrap(), r#"{"b":1,"a":2}"#);
    client(&url, "").sekai_api(&request).await.unwrap();
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        [
            (
                "/internal/sekai-api".to_string(),
                Some("Bearer secret".to_string()),
                Some("1".to_string()),
                r#"{"server":"jp","method":"GET","path":"/system"}"#.to_string(),
            ),
            (
                "/internal/sekai-api".to_string(),
                None,
                Some("1".to_string()),
                r#"{"server":"jp","method":"GET","path":"/system"}"#.to_string(),
            ),
        ]
    );
}

#[tokio::test]
async fn envelopes_statuses_and_garbage_become_typed_errors() {
    let (url, _) = peer(|path| match path {
        "/internal/sekai-api" => {
            json(r#"{"ok":false,"status":418,"kind":"invalid_http_status","message":"m"}"#)
        }
        "/internal/sekai-image" => (StatusCode::BAD_GATEWAY, "down").into_response(),
        _ => json("not json"),
    })
    .await;
    let request = InternalApiRequest {
        server: "jp".to_string(),
        method: "GET".to_string(),
        path: "/x".to_string(),
        params: None,
        body: None,
    };
    match client(&url, "t").sekai_api(&request).await {
        Err(CallError::Remote(remote)) => assert_eq!(
            remote,
            RemoteError {
                kind: "invalid_http_status".to_string(),
                status: Some(418),
                message: Some("m".to_string()),
                gate: None,
            }
        ),
        other => panic!("{other:?}"),
    }
    let image = InternalImageRequest {
        server: "jp".to_string(),
        kind: ImageKind::CpMysekai,
        param1: "a".to_string(),
        param2: "b".to_string(),
    };
    match client(&url, "t").sekai_image(&image).await {
        Err(CallError::Status { status, body }) => {
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert_eq!(body.as_deref(), Some("down"));
        }
        other => panic!("{other:?}"),
    }
    let stream = GameStreamRequest {
        server: "jp".to_string(),
        path: "/x".to_string(),
    };
    assert!(matches!(
        client(&url, "t").game_stream(&stream).await,
        Err(CallError::Decode(_))
    ));
    assert!(matches!(
        client("http://127.0.0.1:1", "t").master_version("jp").await,
        Err(CallError::Send(_))
    ));
}

// A relayed call's error envelope carries the peer's login gate verdict
// from its header; other endpoints and an unknown value carry none.
#[tokio::test]
async fn relayed_errors_carry_the_peers_gate_verdict() {
    let (url, _) = peer(|path| {
        let envelope = r#"{"ok":false,"kind":"upgrade_required","message":"Upgrade required"}"#;
        let gate = match path {
            "/internal/sekai-api" => "identity",
            "/internal/sekai-image" => "route",
            _ => "something-new",
        };
        (
            [("content-type", "application/json"), (GATE_HEADER, gate)],
            envelope,
        )
            .into_response()
    })
    .await;
    let request = InternalApiRequest {
        server: "cn".to_string(),
        method: "GET".to_string(),
        path: "/x".to_string(),
        params: None,
        body: None,
    };
    match client(&url, "t").sekai_api(&request).await {
        Err(CallError::Remote(remote)) => {
            assert_eq!(remote.kind, "upgrade_required");
            assert_eq!(remote.gate, Some(GateReason::Identity));
        }
        other => panic!("{other:?}"),
    }
    let image = InternalImageRequest {
        server: "cn".to_string(),
        kind: ImageKind::CpMysekai,
        param1: "a".to_string(),
        param2: "b".to_string(),
    };
    match client(&url, "t").sekai_image(&image).await {
        Err(CallError::Remote(remote)) => assert_eq!(remote.gate, Some(GateReason::Route)),
        other => panic!("{other:?}"),
    }
    match client(&url, "t")
        .game_stream(&GameStreamRequest {
            server: "cn".to_string(),
            path: "/x".to_string(),
        })
        .await
    {
        Err(CallError::Remote(remote)) => assert_eq!(remote.gate, None),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn byte_endpoints_tell_bytes_from_envelopes() {
    let (url, _) = peer(|path| match path {
        "/internal/sekai-image" => {
            ([("content-type", "image/png")], vec![1u8, 2, 3]).into_response()
        }
        "/internal/game-stream" => (
            [
                ("content-type", "application/octet-stream"),
                (sekai_internal::GAME_STATUS_HEADER, "404"),
            ],
            vec![9u8],
        )
            .into_response(),
        "/internal/master/jp/bundle" => {
            ([("content-type", "application/x-tar")], vec![0u8; 4]).into_response()
        }
        _ => json(
            r#"{"ok":false,"kind":"not_found","message":"Not found: master_dir not configured"}"#,
        ),
    })
    .await;
    let image = InternalImageRequest {
        server: "jp".to_string(),
        kind: ImageKind::CpMusicScore,
        param1: "a".to_string(),
        param2: "b".to_string(),
    };
    assert_eq!(
        client(&url, "t").sekai_image(&image).await.unwrap(),
        [1, 2, 3]
    );
    let stream = client(&url, "t")
        .game_stream(&GameStreamRequest {
            server: "jp".to_string(),
            path: "/x".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(stream.game_status, 404);
    assert_eq!(&stream.response.bytes().await.unwrap()[..], [9]);
    let bundle = client(&url, "t").master_bundle("jp", false).await.unwrap();
    assert_eq!(bundle.bytes().await.unwrap().len(), 4);
    // A JSON 200 from the bundle endpoint is the owner's error, never a tar.
    match client(&url, "t").master_bundle("en", true).await {
        Err(CallError::Remote(remote)) => assert_eq!(remote.kind, "not_found"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn version_reads_the_bare_file_and_the_error_envelope() {
    let (url, seen) = peer(|path| match path {
        "/internal/master/jp/version" => json(
            r#"{"appVersion":"6.0.2","appHash":"h","dataVersion":"6.0.0.48","assetVersion":"a","assetHash":"x","cdnVersion":7}"#,
        ),
        _ => json(r#"{"ok":false,"kind":"io","message":"IO error: version file: gone"}"#),
    })
    .await;
    let version = client(&url, "t").master_version("jp").await.unwrap();
    assert_eq!(
        (version.data_version.as_str(), version.cdn_version),
        ("6.0.0.48", 7)
    );
    match client(&url, "t").master_version("kr").await {
        Err(e @ CallError::Remote(_)) => {
            assert_eq!(e.to_string(), "io: IO error: version file: gone")
        }
        other => panic!("{other:?}"),
    }
    let paths: Vec<String> = seen.lock().unwrap().iter().map(|s| s.0.clone()).collect();
    assert_eq!(
        paths,
        ["/internal/master/jp/version", "/internal/master/kr/version"]
    );
}

#[tokio::test]
async fn pushes_and_probes_read_their_results() {
    let (url, seen) = peer(|path| match path {
        "/internal/accounts" => {
            json(r#"{"ok":true,"status":200,"data":{"changed":true,"count":2}}"#)
        }
        "/internal/app-identity" => json(r#"{"ok":false,"kind":"parse","message":"bad"}"#),
        "/internal/login-probe" => {
            json(r#"{"ok":false,"kind":"no_account","message":"No account"}"#)
        }
        _ => (StatusCode::UNAUTHORIZED, "").into_response(),
    })
    .await;
    let push = AccountPushRequest {
        server: "jp".to_string(),
        accounts: vec![serde_json::json!({"userId": "1"})],
        clear: false,
    };
    assert!(client(&url, "t").push_accounts(&push).await.unwrap());
    match client(&url, "t")
        .push_app_identity(&AppIdentityRequest {
            server: "jp".to_string(),
            app_version: "6.1.0".to_string(),
            app_hash: "h".to_string(),
        })
        .await
    {
        Err(CallError::Remote(remote)) => assert_eq!(remote.message.as_deref(), Some("bad")),
        other => panic!("{other:?}"),
    }
    match client(&url, "t").login_probe("jp").await {
        Err(CallError::Remote(remote)) => {
            assert_eq!((remote.kind.as_str(), remote.status), ("no_account", None))
        }
        other => panic!("{other:?}"),
    }
    match client(&url, "t")
        .master_updated(&serde_json::json!({"server": "jp", "dataVersion": "1"}))
        .await
    {
        Err(CallError::Status { status, body }) => {
            assert_eq!((status, body), (StatusCode::UNAUTHORIZED, None))
        }
        other => panic!("{other:?}"),
    }
    let bodies: Vec<String> = seen.lock().unwrap().iter().map(|s| s.3.clone()).collect();
    assert_eq!(
        bodies,
        [
            r#"{"server":"jp","accounts":[{"userId":"1"}],"clear":false}"#,
            r#"{"server":"jp","appVersion":"6.1.0","appHash":"h"}"#,
            r#"{"server":"jp"}"#,
            r#"{"server":"jp","dataVersion":"1"}"#,
        ]
    );
}
