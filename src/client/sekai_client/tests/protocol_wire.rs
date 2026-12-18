//! Golden request transcripts per protocol family: every request a CP (JP)
//! and a Nuverse (TW) client sends for a login, a decoded GET and POST, the
//! images, a version check and (CP) a master split download, byte for byte (method, path and query, every
//! header but `host` and the random `x-request-id` value, and the SHA-256 of
//! the encrypted body). The transcripts were captured from the client before
//! the family-specific code moved behind `protocol::Protocol`; any change to
//! them is a change to what the game servers see.

use super::*;

type Transcript = Arc<Mutex<Vec<String>>>;

/// A game server stand-in that records every request and answers by path:
/// logins with `login`, the Nuverse login metadata, CP images and blobs,
/// MySekai photos, and any other call with `{"call": n, "userCard": [100, 30]}`.
async fn spawn_recorder(
    login: serde_json::Value,
) -> (String, Transcript, tokio::task::JoinHandle<()>) {
    let transcript = Transcript::default();
    let app = {
        let transcript = transcript.clone();
        Router::new().fallback(
            move |method: axum::http::Method,
                  uri: axum::http::Uri,
                  headers: axum::http::HeaderMap,
                  body: axum::body::Bytes| {
                let transcript = transcript.clone();
                let login = login.clone();
                async move {
                    let n = {
                        let mut transcript = transcript.lock();
                        transcript.push(crate::test_support::describe_request(
                            &method, &uri, &headers, &body,
                        ));
                        transcript.len()
                    };
                    let path = uri.path();
                    let (content_type, body) = if path.ends_with("/auth") {
                        ("application/octet-stream", encrypted(login))
                    } else if path.ends_with("/login") {
                        (
                            "application/octet-stream",
                            encrypted(json!({
                                "dataVersion": "meta-data",
                                "assetVersion": "meta-asset",
                                "cdnVersion": 7
                            })),
                        )
                    } else if path.starts_with("/image/") || path.starts_with("/blob/") {
                        ("image/png", vec![1, 2, 3])
                    } else if path.contains("/mysekai/photo/") {
                        (
                            "application/octet-stream",
                            encrypted(json!({"thumbnail": "AQID"})),
                        )
                    } else {
                        (
                            "application/octet-stream",
                            encrypted(json!({"call": n, "userCard": [100, 30]})),
                        )
                    };
                    AxumResponse::builder()
                        .status(200)
                        .header("content-type", content_type)
                        .header("x-session-token", format!("rotated-{n}"))
                        .body(Body::from(body))
                        .unwrap()
                }
            },
        )
    };
    let (url, task) = spawn_app(app).await;
    (url, transcript, task)
}

/// A schema bundle that restores `userCard` on the profile path, so the
/// transcript test also pins which family restores responses.
fn schema_store() -> Arc<NuverseSchemaStore> {
    let bundle = json!({
        "schemas": [{
            "type": "record",
            "name": "UserCard",
            "fields": [
                {"name": "cardId", "type": "int", "msgpack_key": 0},
                {"name": "level", "type": "int", "msgpack_key": 1}
            ]
        }],
        "api": [{
            "path": "/user/{userId}/profile",
            "fields": [{"selector": "userCard", "schema": "UserCard"}]
        }]
    });
    Arc::new(NuverseSchemaStore::from_slice(&serde_json::to_vec(&bundle).unwrap()).unwrap())
}

async fn client_with_store(region: ServerRegion, url: &str) -> (SekaiClient, std::path::PathBuf) {
    let root = temp_dir("protocol_wire");
    let client = SekaiClient::new(
        region,
        config(url, &root),
        None,
        None,
        SekaiClient::build_http_client(None).unwrap(),
        Some(crate::client::RegionSchema::fixed(region, schema_store())),
    )
    .await
    .unwrap();
    (client, root)
}

const CP_TRANSCRIPT: &str = r"PUT /api/user/10/auth?refreshUpdatedResources=False
  accept-encoding: zstd,gzip,br
  accept: */*
  content-length: 64
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-test: yes
  body: c514c3d2054f4479

GET /api/user/10/profile
  accept-encoding: zstd,gzip,br
  accept: */*
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-session-token: login-token
  x-test: yes
  body: -

POST /api/user/10/x
  accept-encoding: zstd,gzip,br
  accept: */*
  content-length: 16
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-session-token: rotated-2
  x-test: yes
  body: 5f9d7e452acfaaca

GET /image/mysekai-photo/p/q
  accept-encoding: zstd,gzip,br
  accept: */*
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-session-token: rotated-3
  x-test: yes
  body: -

GET /blob/custom-music-score/full/m/n
  accept-encoding: zstd,gzip,br
  accept: */*
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-session-token: rotated-4
  x-test: yes
  body: -

PUT /api/user/10/auth?refreshUpdatedResources=False
  accept-encoding: zstd,gzip,br
  accept: */*
  content-length: 64
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-session-token: rotated-5
  x-test: yes
  body: c514c3d2054f4479

GET /api/split
  accept-encoding: zstd,gzip,br
  accept: */*
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-session-token: login-token
  x-test: yes
  body: -";

const NUVERSE_TRANSCRIPT: &str = r"POST /api/user/auth
  accept-encoding: zstd,gzip,br
  accept: */*
  content-length: 48
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-test: yes
  body: 7b4b380758ba1b2a

GET /api/user/99/profile
  accept-encoding: zstd,gzip,br
  accept: */*
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-session-token: login-token
  x-test: yes
  body: -

POST /api/user/99/profile
  accept-encoding: zstd,gzip,br
  accept: */*
  content-length: 16
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-session-token: rotated-2
  x-test: yes
  body: 5f9d7e452acfaaca

GET /api/user/5/mysekai/photo/6
  accept-encoding: zstd,gzip,br
  accept: */*
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-session-token: rotated-3
  x-test: yes
  body: -

POST /api/user/auth
  accept-encoding: zstd,gzip,br
  accept: */*
  content-length: 48
  x-app-hash: hash
  x-app-version: 6.0.2
  x-asset-version: asset
  x-data-version: data
  x-request-id: *
  x-session-token: rotated-4
  x-test: yes
  body: c290f6c067c02865

POST /api/user/99/login
  accept-encoding: zstd,gzip,br
  accept: */*
  content-length: 16
  x-app-hash: hash
  x-app-version: 6.0.2
  x-request-id: *
  x-session-token: login-token
  x-test: yes
  body: b9cd10e02e9c82e7";

// A CP client: PUT login on the account's own path, no login metadata, no
// response restoration (even with a schema store), images from the API host
// with the session, and the master split on the checked session (the
// version check's own token, unrestored).
#[tokio::test]
async fn cp_requests_match_the_golden_transcript() {
    let (url, transcript, task) = spawn_recorder(json!({
        "sessionToken": "login-token",
        "dataVersion": "login-data",
        "assetVersion": "login-asset",
        "assetHash": "login-hash",
        "suiteMasterSplitPath": ["split"]
    }))
    .await;
    let (client, root) = client_with_store(ServerRegion::Jp, &url).await;
    write_accounts(&root, &["10"]);
    client.init().await.unwrap();
    assert_eq!(client.session_count(), 1);

    let (profile, status) = client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(
        (profile, status),
        (json!({"call": 2, "userCard": [100, 30]}), 200)
    );
    let (posted, _) = client
        .post_game_api_body("/user/{userId}/x", &json!({"a": 1}), None)
        .await
        .unwrap();
    assert_eq!(posted, json!({"call": 3, "userCard": [100, 30]}));
    assert_eq!(
        client.get_cp_mysekai_image("/p/q").await.unwrap(),
        vec![1, 2, 3]
    );
    assert_eq!(
        client.get_cp_custom_music_score("m/n").await.unwrap(),
        vec![1, 2, 3]
    );
    let session = client.get_session().unwrap();
    let metadata = client.probe_login(&session).await.unwrap();
    assert_eq!(metadata.data_version, "login-data");
    assert_eq!(metadata.suite_master_split_path, ["split"]);
    // The master split the producer downloads with the checked session
    // (`LocalAccounts` -> `SessionSplits`, a raw GET).
    let payloads = client.protocol().master_payloads(&metadata, "");
    let [crate::client::protocol::MasterPayload::ApiPath(split)] = payloads.as_slice() else {
        panic!("{payloads:?}");
    };
    let dest = root.join("split.bin");
    use crate::updater::master_source::PayloadSource;
    crate::updater::master_source::SessionSplits::new(&client, session.clone())
        .fetch_split(split, &dest)
        .await
        .unwrap();

    assert_eq!(transcript.lock().join("\n\n"), CP_TRANSCRIPT);
    task.abort();
    std::fs::remove_dir_all(root).unwrap();
}

// A Nuverse client: POST login on the shared path, the user id taken from
// the login, response restoration through the schema store (GET only), the
// MySekai photo as a game call, and a version check that reads the login
// metadata when the login carries no versions.
#[tokio::test]
async fn nuverse_requests_match_the_golden_transcript() {
    let (url, transcript, task) = spawn_recorder(json!({
        "sessionToken": "login-token",
        "userRegistration": {"userId": "99"}
    }))
    .await;
    let (client, root) = client_with_store(ServerRegion::Tw, &url).await;
    std::fs::write(
        root.join("accounts/7.json"),
        r#"{"userId":"7","deviceId":"d","accessToken":"t"}"#,
    )
    .unwrap();
    client.init().await.unwrap();
    assert_eq!(client.get_session().unwrap().user_id(), "99");

    let (profile, status) = client.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(
        (profile, status),
        (
            json!({"call": 2, "userCard": {"cardId": 100, "level": 30}}),
            200
        )
    );
    let (posted, _) = client
        .post_game_api_body(PROFILE, &json!({"a": 1}), None)
        .await
        .unwrap();
    assert_eq!(posted, json!({"call": 3, "userCard": [100, 30]}));
    assert_eq!(
        client.get_nuverse_mysekai_image("5", "6").await.unwrap(),
        vec![1, 2, 3]
    );
    let session = client.get_session().unwrap();
    let metadata = client.probe_login(&session).await.unwrap();
    assert_eq!(
        (
            metadata.data_version.as_str(),
            metadata.asset_version.as_str(),
            metadata.cdn_version
        ),
        ("meta-data", "meta-asset", 7)
    );
    assert_eq!(
        client.wire_header("X-Data-Version").as_deref(),
        Some("meta-data")
    );

    assert_eq!(transcript.lock().join("\n\n"), NUVERSE_TRANSCRIPT);
    task.abort();
    std::fs::remove_dir_all(root).unwrap();
}
