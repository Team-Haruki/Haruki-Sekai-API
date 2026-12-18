//! Node-to-node internal API: lets a peer Haruki Sekai API node execute a game
//! API call on this node's local accounts.
//!
//! Trust model: the caller is another Haruki node holding a token for the
//! endpoint's capability (`backend.internal_tokens.<capability>`, or the
//! legacy all-capability `backend.internal_token`), reached over a private
//! network (VPN/overlay). The check is a layer on the routes
//! (`sekai_internal::RequireCapability`, see `api::routes`), so it runs
//! before a handler parses the body; a capability with no token is disabled
//! and answers 404, so a node never exposes forwarding by default. The DTOs
//! and paths are `sekai_internal`'s. Requests execute on the local
//! [`SekaiClient`] only — never through this node's own upstream router — so
//! forwarding cannot loop between nodes. A standby region
//! (`account_sync.receive`) refuses the endpoints that would log in for a
//! peer (`standby_refusal`).

use std::sync::Arc;

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::Value as JsonValue;

use crate::client::{SekaiClient, VersionError, VersionEvent};
use crate::config::ServerRegion;
use crate::error::AppError;
use crate::upstream::{
    AccountPushRequest, AppIdentityRequest, GameStreamRequest, InternalApiRequest,
    InternalApiResponse, InternalImageRequest, LoginProbeRequest, LoginProbeResponse,
};
use crate::AppState;
use sekai_internal::{paths, AccountPushResult, AppIdentityResult};

use crate::updater::master::{
    MASTER_HEADER_TIMEOUT_SECS, MASTER_STALL_TIMEOUT_SECS, MASTER_TOTAL_TIMEOUT_SECS,
};

/// One startup line naming which `/internal` capabilities are enabled and
/// by which token (never the tokens themselves).
pub fn auth_summary(backend: &crate::config::BackendConfig) -> String {
    use sekai_internal::Capability;
    let auth = backend.internal_auth();
    if Capability::ALL.into_iter().all(|c| !auth.enabled(c)) {
        return "Internal API disabled (no backend.internal_token / internal_tokens)".to_string();
    }
    let own = backend.internal_tokens.configured();
    let parts: Vec<String> = Capability::ALL
        .into_iter()
        .map(|c| {
            let how = if own.contains(&c) && auth.has_legacy() {
                "own+legacy"
            } else if own.contains(&c) {
                "own"
            } else if auth.has_legacy() {
                "legacy"
            } else {
                "off"
            };
            format!("{}={}", c.as_str(), how)
        })
        .collect();
    format!("Internal API capabilities: {}", parts.join(" "))
}

fn envelope_response(envelope: &InternalApiResponse) -> Response {
    // serde_json (preserve_order) keeps game response key order intact;
    // sonic_rs must not be used here.
    match serde_json::to_string(envelope) {
        Ok(json) => (StatusCode::OK, [("content-type", "application/json")], json).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("envelope serialization failed: {e}"),
        )
            .into_response(),
    }
}

/// The error envelope of a call this node relayed for a peer
/// (`sekai-api`, `sekai-image`), with the region's login gate verdict in
/// `x-haruki-gate` while the gate is closed and the error is login-class
/// (`SekaiClient::gate_reason_for`): the peer's router fails over on it
/// unless the verdict is `identity` (`sekai_internal::gate`).
fn relayed_error_response(client: &SekaiClient, e: &AppError) -> Response {
    let mut response = envelope_response(&error_envelope(e));
    if let Some(reason) = client.gate_reason_for(e) {
        response.headers_mut().insert(
            sekai_internal::GATE_HEADER,
            axum::http::HeaderValue::from_static(reason.as_str()),
        );
    }
    response
}

fn error_envelope(e: &AppError) -> InternalApiResponse {
    let status = match e {
        AppError::Unknown { status, .. } => Some(*status),
        AppError::InvalidHttpStatus(status) => Some(*status),
        _ => None,
    };
    InternalApiResponse::error(e.kind(), status, e.to_string())
}

/// Why this node refuses `path` for `region`, when the region is a standby
/// here (`account_sync.receive`); `None` otherwise.
///
/// A standby holds the master's accounts logged out: its sessions log in
/// only when its own router falls back to the local client (that path calls
/// the client directly and never comes through here). A peer that asks it to
/// run a game call, a login probe or a byte stream would make it log in
/// beside the master, and the two would displace each other's sessions. The
/// refusal is answered as `no_client`, the answer of a node that does not
/// serve the region at all: every caller, of any version, treats it as a
/// target fault and moves on to its next target, and nothing here logs in.
/// Account pushes, app identity, master reads and the egress report and
/// switch stay allowed: `PUT /internal/egress` is the operator's control
/// (`egress_admin`), it logs nothing in, and a standby serving through a
/// primary IP ban may need its route moved without a restart.
fn standby_refusal(
    state: &AppState,
    region: ServerRegion,
    endpoint: &'static str,
    path: &str,
) -> Option<String> {
    let standby = state
        .config
        .servers
        .get(&region)
        .is_some_and(|server| server.is_standby());
    if !standby {
        return None;
    }
    crate::telemetry::internal_standby_refusal(region, endpoint);
    tracing::warn!(
        "{} Refused {} from a peer: the region is a standby on this node (account_sync.receive)",
        region.as_str().to_uppercase(),
        path
    );
    Some(format!(
        "{} is a standby region on this node (account_sync.receive): it does not serve {} \
         for peers; call the region's master",
        region.as_str(),
        path
    ))
}

/// [`standby_refusal`] as the error envelope the endpoint answers.
fn standby_envelope(
    state: &AppState,
    region: ServerRegion,
    endpoint: &'static str,
    path: &str,
) -> Option<Response> {
    standby_refusal(state, region, endpoint, path).map(|message| {
        envelope_response(&InternalApiResponse::error(
            AppError::NoClientAvailable.kind(),
            None,
            message,
        ))
    })
}

pub async fn post_sekai_api(
    State(state): State<Arc<AppState>>,
    Json(req): Json<InternalApiRequest>,
) -> Response {
    let region: ServerRegion = match req.server.parse() {
        Ok(r) => r,
        Err(_) => {
            return envelope_response(&error_envelope(&AppError::InvalidServerRegion(
                req.server.clone(),
            )));
        }
    };
    if let Some(refused) = standby_envelope(&state, region, "sekai_api", paths::SEKAI_API) {
        return refused;
    }
    let Some(client) = state.clients.get(&region) else {
        return envelope_response(&error_envelope(&AppError::NoClientAvailable));
    };

    let result = match req.method.as_str() {
        "GET" => client.get_game_api(&req.path, req.params.as_ref()).await,
        "POST" => {
            let body = req.body.clone().unwrap_or(JsonValue::Null);
            client
                .post_game_api_body(&req.path, &body, req.params.as_ref())
                .await
        }
        other => Err(AppError::ParseError(format!(
            "unsupported method '{other}'"
        ))),
    };

    match result {
        Ok((data, status)) => envelope_response(&InternalApiResponse::data(Some(status), data)),
        Err(e) => relayed_error_response(client, &e),
    }
}

pub use sekai_internal::EgressSwitchRequest;

fn egress_report(client: &SekaiClient) -> JsonValue {
    let mut report = serde_json::to_value(client.egress_status()).unwrap_or(JsonValue::Null);
    if let Some(object) = report.as_object_mut() {
        object.insert("sessions".to_string(), client.session_count().into());
    }
    report
}

fn data_envelope(data: JsonValue) -> Response {
    envelope_response(&InternalApiResponse::data(Some(200), data))
}

/// GET /internal/egress — every local region's egress state: active route,
/// configured routes, login gate, last error, switch history, session count.
pub async fn get_egress(State(state): State<Arc<AppState>>) -> Response {
    let regions: serde_json::Map<String, JsonValue> = state
        .clients
        .iter()
        .map(|(region, client)| (region.as_str().to_string(), egress_report(client)))
        .collect();
    data_envelope(JsonValue::Object(regions))
}

/// PUT /internal/egress — operator control of a region's egress without a
/// restart: switch to a named route and/or hold it. Sessions log in again
/// through the new route before their next call.
pub async fn put_egress(
    State(state): State<Arc<AppState>>,
    Json(req): Json<EgressSwitchRequest>,
) -> Response {
    let region: ServerRegion = match req.server.parse() {
        Ok(r) => r,
        Err(_) => {
            return envelope_response(&error_envelope(&AppError::InvalidServerRegion(
                req.server.clone(),
            )));
        }
    };
    let Some(client) = state.clients.get(&region) else {
        return envelope_response(&error_envelope(&AppError::NoClientAvailable));
    };
    let result = match (req.egress.as_deref(), req.hold) {
        (Some(name), hold) => client.switch_egress(name, hold),
        (None, Some(hold)) => {
            client.hold_egress(hold);
            Ok(())
        }
        (None, None) => Err(AppError::ParseError(
            "expected 'egress' and/or 'hold'".to_string(),
        )),
    };
    match result {
        Ok(()) => data_envelope(egress_report(client)),
        Err(e) => envelope_response(&error_envelope(&e)),
    }
}

/// POST /internal/accounts — the master pushes a region's account set to this
/// standby node. Accepted only when the region opted in with
/// `account_sync.receive`; the set replaces the previous pushed set on disk
/// and is loaded (logged out) before the push is acknowledged.
pub async fn post_accounts(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AccountPushRequest>,
) -> Response {
    let region: ServerRegion = match req.server.parse() {
        Ok(r) => r,
        Err(_) => {
            return envelope_response(&error_envelope(&AppError::InvalidServerRegion(
                req.server.clone(),
            )));
        }
    };
    let Some(client) = state.clients.get(&region) else {
        return envelope_response(&error_envelope(&AppError::NoClientAvailable));
    };
    match client.import_accounts(&req.accounts, req.clear).await {
        Ok(changed) => data_envelope(
            serde_json::to_value(AccountPushResult {
                changed,
                count: req.accounts.len(),
            })
            .unwrap_or(JsonValue::Null),
        ),
        Err(e) => envelope_response(&error_envelope(&e)),
    }
}

/// POST /internal/login-probe — log in with this node's own accounts for the
/// given region and return only the version metadata the login yields, so a
/// peer can drive master production without holding accounts. Session tokens
/// and credentials never leave this node.
pub async fn post_login_probe(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LoginProbeRequest>,
) -> Response {
    let region: ServerRegion = match req.server.parse() {
        Ok(r) => r,
        Err(_) => {
            return envelope_response(&error_envelope(&AppError::InvalidServerRegion(
                req.server.clone(),
            )));
        }
    };
    if let Some(message) = standby_refusal(&state, region, "login_probe", paths::LOGIN_PROBE) {
        return probe_response(&LoginProbeResponse::error(
            AppError::NoClientAvailable.kind(),
            message,
        ));
    }
    let Some(client) = state.clients.get(&region) else {
        return envelope_response(&error_envelope(&AppError::NoClientAvailable));
    };
    let Some(session) = client.get_session() else {
        return envelope_response(&error_envelope(&AppError::NoAccountError));
    };
    // The client's version check: the account's api lock is held for the
    // whole check (it rotates the one-time session token, so this keeps probe
    // ticks invisible to serving requests on the same account), a 426
    // re-reads the version file and logs in once more, and a failure never
    // counts against this node's serving egress route or closes its login
    // gate.
    let login = client.probe_login(&session).await;
    let probe = match login {
        Ok(login) => {
            // Report the identity this login actually used (post-426 refresh
            // included), not whatever the caller has on disk.
            let app = client.version();
            LoginProbeResponse {
                ok: true,
                kind: None,
                message: None,
                data_version: login.data_version,
                asset_version: login.asset_version,
                asset_hash: login.asset_hash,
                cdn_version: login.cdn_version,
                suite_master_split_path: login.suite_master_split_path,
                app_version: app.app_version,
                app_hash: app.app_hash,
            }
        }
        Err(e) => LoginProbeResponse::error(e.kind(), e.to_string()),
    };
    probe_response(&probe)
}

fn probe_response(probe: &LoginProbeResponse) -> Response {
    match serde_json::to_string(probe) {
        Ok(json) => (StatusCode::OK, [("content-type", "application/json")], json).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("probe serialization failed: {e}"),
        )
            .into_response(),
    }
}

/// POST /internal/app-identity — record the appVersion/appHash this node's
/// accounts must log in with. Replaces the removed polling AppHash updater:
/// whoever learns of a new app build (sekai-apphash, or the registry's
/// `PUT /v1/app/{region}`) pushes it here; the node writes it into the
/// region's version file under the version lock and reloads its login
/// headers at once, so the next login already uses the new identity. This
/// push is authoritative and unconditional (a downgrade included); only
/// node-to-node adoption is forward-only. A change notifies the region's
/// `master_sync.notify` peers so they follow it without a master update.
pub async fn post_app_identity(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AppIdentityRequest>,
) -> Response {
    let (region, config) = match region_config(&state, &req.server) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if config.version_path.is_empty() {
        return envelope_response(&error_envelope(&AppError::NotFound(
            "version_path not configured".to_string(),
        )));
    }
    let app = sekai_core::version::AppIdentity {
        app_version: req.app_version,
        app_hash: req.app_hash,
    };
    if !app.is_known() {
        return envelope_response(&error_envelope(&AppError::ParseError(
            "appVersion or appHash is required".to_string(),
        )));
    }
    let Some(version_state) = state.version_state(region) else {
        return envelope_response(&error_envelope(&AppError::NotFound(format!(
            "region {} not configured",
            req.server
        ))));
    };
    // Written unconditionally (a downgrade included), then applied.
    let changed = match version_state.apply(VersionEvent::Pushed(app)).await {
        Ok(applied) => applied.file_changed,
        Err(VersionError::Persist(e)) => return envelope_response(&error_envelope(&e)),
        // The file is written; a failed header reload must still surface so
        // the (idempotent) push is retried rather than recorded as delivered
        // while the running client keeps logging in with the old identity.
        Err(VersionError::Apply { error, .. }) if state.clients.contains_key(&region) => {
            return envelope_response(&error_envelope(&AppError::Internal(format!(
                "app identity written but header refresh failed: {error}"
            ))));
        }
        // No client logs in with it; the read below reports the file.
        Err(VersionError::Apply { file_changed, .. }) => file_changed,
    };
    let current: sekai_core::version::VersionInfo = match tokio::fs::read(&config.version_path)
        .await
        .map_err(|e| AppError::IoError(format!("version file: {e}")))
        .and_then(|data| {
            sonic_rs::from_slice(&data)
                .map_err(|e| AppError::ParseError(format!("version file: {e}")))
        }) {
        Ok(v) => v,
        Err(e) => return envelope_response(&error_envelope(&e)),
    };
    if changed {
        tracing::info!(
            "{} App identity updated via webhook: appVersion={} appHash={}",
            region.as_str().to_uppercase(),
            current.app_version,
            current.app_hash.chars().take(16).collect::<String>()
        );
        // Peers that pull this region (and the registry) follow the owner's
        // app identity on their next check; trigger it now.
        let peers = config.master_sync.notify.clone();
        if !peers.is_empty() {
            let data_version = current.data_version.clone();
            tokio::spawn(async move {
                let http = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(30))
                    .build()
                    .unwrap_or_default();
                crate::updater::master::notify_sync_peers(&http, region, &peers, &data_version)
                    .await;
            });
        }
    }
    let result = AppIdentityResult {
        changed,
        app_version: current.app_version,
        app_hash: current.app_hash,
    };
    envelope_response(&InternalApiResponse::data(
        None,
        serde_json::to_value(result).unwrap_or(JsonValue::Null),
    ))
}

/// POST /internal/game-stream — execute an authenticated game GET with this
/// node's accounts and relay the response body back UNTOUCHED (still
/// AES-encrypted), streamed chunk by chunk so this node never buffers or
/// decodes it. Success is an octet stream; errors come back as a 200 JSON
/// envelope (content type disambiguates), keeping the "non-200 transport
/// status = node fault" convention.
pub async fn post_game_stream(
    State(state): State<Arc<AppState>>,
    Json(req): Json<GameStreamRequest>,
) -> Response {
    let region: ServerRegion = match req.server.parse() {
        Ok(r) => r,
        Err(_) => {
            return envelope_response(&error_envelope(&AppError::InvalidServerRegion(
                req.server.clone(),
            )));
        }
    };
    if let Some(refused) = standby_envelope(&state, region, "game_stream", paths::GAME_STREAM) {
        return refused;
    }
    let Some(client) = state.clients.get(&region) else {
        return envelope_response(&error_envelope(&AppError::NoClientAvailable));
    };
    match client
        .get_game_api_raw(
            &req.path,
            crate::client::RawTimeouts {
                headers: std::time::Duration::from_secs(MASTER_HEADER_TIMEOUT_SECS),
                total: std::time::Duration::from_secs(MASTER_TOTAL_TIMEOUT_SECS),
            },
        )
        .await
    {
        Ok(resp) => {
            let game_status = resp.status().as_u16();
            // Same bounds as the local master download: the relayed body
            // ends on a stall, not after a fixed time.
            let stream = crate::client::helper::body_stream(
                resp,
                Some(std::time::Duration::from_secs(MASTER_STALL_TIMEOUT_SECS)),
            );
            (
                StatusCode::OK,
                [
                    ("content-type", "application/octet-stream".to_string()),
                    (sekai_internal::GAME_STATUS_HEADER, game_status.to_string()),
                ],
                axum::body::Body::from_stream(stream),
            )
                .into_response()
        }
        Err(e) => envelope_response(&error_envelope(&e)),
    }
}

/// POST /internal/sekai-image — fetch an image with this node's local client
/// for a peer node. Success is raw bytes with the kind's content type; errors
/// come back as a 200 JSON envelope (the content type disambiguates), keeping
/// the "non-200 transport status = node fault" failover convention intact.
pub async fn post_sekai_image(
    State(state): State<Arc<AppState>>,
    Json(req): Json<InternalImageRequest>,
) -> Response {
    let region: ServerRegion = match req.server.parse() {
        Ok(r) => r,
        Err(_) => {
            return envelope_response(&error_envelope(&AppError::InvalidServerRegion(
                req.server.clone(),
            )));
        }
    };
    if let Some(refused) = standby_envelope(&state, region, "sekai_image", paths::SEKAI_IMAGE) {
        return refused;
    }
    let Some(client) = state.clients.get(&region) else {
        return envelope_response(&error_envelope(&AppError::NoClientAvailable));
    };
    match crate::upstream::execute_local_image(client, req.kind, &req.param1, &req.param2).await {
        Ok(bytes) => (
            StatusCode::OK,
            [("content-type", req.kind.content_type())],
            bytes,
        )
            .into_response(),
        Err(e) => relayed_error_response(client, &e),
    }
}

/// Resolve a `{server}` path segment to the region's ServerConfig. Master
/// endpoints work from config alone so an owner node can serve them even for
/// a region whose client failed to initialize.
fn region_config<'a>(
    state: &'a AppState,
    server: &str,
) -> Result<(ServerRegion, &'a crate::config::ServerConfig), Box<Response>> {
    let region: ServerRegion = server.parse().map_err(|_| {
        Box::new(envelope_response(&error_envelope(
            &AppError::InvalidServerRegion(server.to_string()),
        )))
    })?;
    let config = state.config.servers.get(&region).ok_or_else(|| {
        Box::new(envelope_response(&error_envelope(&AppError::NotFound(
            format!("region {} not configured", server),
        ))))
    })?;
    Ok((region, config))
}

/// GET /internal/master/{server}/version — the region's version file, for
/// cheap peer polling.
pub async fn get_master_version(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(server): axum::extract::Path<String>,
) -> Response {
    let (_region, config) = match region_config(&state, &server) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if config.version_path.is_empty() {
        return envelope_response(&error_envelope(&AppError::NotFound(
            "version_path not configured".to_string(),
        )));
    }
    match tokio::fs::read(&config.version_path).await {
        Ok(data) => match sonic_rs::from_slice::<sekai_core::version::VersionInfo>(&data) {
            Ok(info) => match serde_json::to_string(&info) {
                Ok(json) => {
                    (StatusCode::OK, [("content-type", "application/json")], json).into_response()
                }
                Err(e) => envelope_response(&error_envelope(&AppError::ParseError(e.to_string()))),
            },
            Err(e) => envelope_response(&error_envelope(&AppError::ParseError(format!(
                "version file: {e}"
            )))),
        },
        Err(e) => envelope_response(&error_envelope(&AppError::IoError(format!(
            "version file: {e}"
        )))),
    }
}

// The manifest, its content hash and the bundle format moved to
// `sekai-core` (the registry and the ingest use them without this module);
// re-exported here, the fallible helpers with their errors as `AppError`.
pub use sekai_core::manifest::{
    manifest_content_hash, MasterManifest, MasterManifestFile, MasterUpdatedNotice,
};

/// SHA-256 of a master file, served from the (mtime, size)-validated cache
/// ([`sekai_core::manifest::file_sha256`]).
pub fn file_sha256(path: &std::path::Path, meta: &std::fs::Metadata) -> Result<String, AppError> {
    Ok(sekai_core::manifest::file_sha256(path, meta)?)
}

/// Build the manifest for `master_dir` (blocking: hashes changed files;
/// [`sekai_core::manifest::build_master_manifest`]).
pub fn build_master_manifest(
    region: ServerRegion,
    master_dir: &str,
    version_path: &str,
) -> Result<MasterManifest, AppError> {
    Ok(sekai_core::manifest::build_master_manifest(
        region,
        master_dir,
        version_path,
    )?)
}

/// GET /internal/master/{server}/manifest — version identity plus the
/// name/size/sha256 of every master file, for consumers that pin a version
/// or fetch only what changed.
pub async fn get_master_manifest(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(server): axum::extract::Path<String>,
) -> Response {
    let (region, config) = match region_config(&state, &server) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if config.master_dir.is_empty() {
        return envelope_response(&error_envelope(&AppError::NotFound(
            "master_dir not configured".to_string(),
        )));
    }
    let master_dir = config.master_dir.clone();
    let version_path = config.version_path.clone();
    let built = tokio::task::spawn_blocking(move || {
        build_master_manifest(region, &master_dir, &version_path)
    })
    .await;
    let manifest = match built {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => return envelope_response(&error_envelope(&e)),
        Err(e) => {
            return envelope_response(&error_envelope(&AppError::Internal(format!(
                "manifest task: {e}"
            ))))
        }
    };
    match serde_json::to_string(&manifest) {
        Ok(json) => (StatusCode::OK, [("content-type", "application/json")], json).into_response(),
        Err(e) => envelope_response(&error_envelope(&AppError::ParseError(e.to_string()))),
    }
}

/// GET /internal/master/{server}/bundle — plain tar of the region's master
/// directory plus its version file (as `__haruki_version__.json`), streamed
/// from a temp file so large masters never sit in memory. Transport
/// compression is left to the CompressionLayer / Accept-Encoding negotiation.
pub async fn get_master_bundle(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(server): axum::extract::Path<String>,
) -> Response {
    let (region, config) = match region_config(&state, &server) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if config.master_dir.is_empty() {
        return envelope_response(&error_envelope(&AppError::NotFound(
            "master_dir not configured".to_string(),
        )));
    }

    let tmp_path = std::env::temp_dir().join(format!(
        "haruki-master-bundle-{}-{}.tar",
        region.as_str(),
        uuid::Uuid::new_v4()
    ));
    let master_dir = config.master_dir.clone();
    let version_path = config.version_path.clone();
    let build_path = tmp_path.clone();
    let build = tokio::task::spawn_blocking(move || {
        build_master_tar(&master_dir, &version_path, &build_path)
    })
    .await;
    let build_result = match build {
        Ok(r) => r,
        Err(e) => Err(AppError::Internal(format!("bundle task: {e}"))),
    };
    if let Err(e) = build_result {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return envelope_response(&error_envelope(&e));
    }

    match tokio::fs::File::open(&tmp_path).await {
        Ok(file) => {
            // Unlink while the fd stays open: the file vanishes from the
            // filesystem now and its blocks are freed when streaming ends,
            // even if the response is aborted midway.
            let _ = tokio::fs::remove_file(&tmp_path).await;
            let stream = tokio_util::io::ReaderStream::with_capacity(
                file,
                sekai_core::fs::FILE_STREAM_CHUNK,
            );
            (
                StatusCode::OK,
                [("content-type", "application/x-tar")],
                axum::body::Body::from_stream(stream),
            )
                .into_response()
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            envelope_response(&error_envelope(&AppError::IoError(e.to_string())))
        }
    }
}

/// Tar up every `*.json` in `master_dir` plus the version file
/// ([`sekai_core::manifest::build_master_tar`]).
pub fn build_master_tar(
    master_dir: &str,
    version_path: &str,
    out_path: &std::path::Path,
) -> Result<(), AppError> {
    Ok(sekai_core::manifest::build_master_tar(
        master_dir,
        version_path,
        out_path,
    )?)
}

/// POST /internal/master-updated — webhook from a region's owner node after it
/// finished a master update. Triggers this node's syncer for the region in the
/// background; the fallback poll covers any failure of the spawned sync.
pub async fn post_master_updated(
    State(state): State<Arc<AppState>>,
    Json(notice): Json<MasterUpdatedNotice>,
) -> Response {
    let region: ServerRegion = match notice.server.parse() {
        Ok(r) => r,
        Err(_) => {
            return envelope_response(&error_envelope(&AppError::InvalidServerRegion(
                notice.server.clone(),
            )));
        }
    };
    let Some(syncer) = state.syncers.get(&region).cloned() else {
        return envelope_response(&error_envelope(&AppError::NotFound(format!(
            "no master sync configured for region {}",
            notice.server
        ))));
    };
    tracing::info!(
        "{} Master-updated webhook received (dataVersion {:?}), starting sync",
        region.as_str().to_uppercase(),
        notice.data_version
    );
    tokio::spawn(async move {
        if let Err(e) = syncer.sync_once().await {
            tracing::error!(
                "{} Webhook-triggered master sync failed (fallback poll will retry): {}",
                region.as_str().to_uppercase(),
                e
            );
        }
    });
    envelope_response(&InternalApiResponse::message("sync triggered"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use axum::body::to_bytes;
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::Json;
    use axum::{http::Uri, Router};

    use super::*;
    use crate::client::SekaiClient;
    use crate::config::{Config, ServerConfig};
    use crate::upstream::{ImageKind, InternalImageRequest};
    use crate::RequestCoalescer;

    const KEY: &str = "00112233445566778899aabbccddeeff";
    const IV: &str = "ffeeddccbbaa99887766554433221100";

    fn temp_dir() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("haruki_internal_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    async fn state(root: &std::path::Path, include_client: bool) -> Arc<AppState> {
        let mut config: Config =
            serde_yaml::from_str("backend:\n  internal_token: secret").unwrap();
        let mut server_config: ServerConfig = serde_yaml::from_str("{}").unwrap();
        server_config.aes_key_hex = KEY.to_string();
        server_config.aes_iv_hex = IV.to_string();
        server_config.account_dir = root.join("accounts").to_string_lossy().into_owned();
        server_config.version_path = root.join("version.json").to_string_lossy().into_owned();
        server_config.master_dir = root.join("master").to_string_lossy().into_owned();
        std::fs::create_dir_all(&server_config.account_dir).unwrap();
        std::fs::create_dir_all(&server_config.master_dir).unwrap();
        config
            .servers
            .insert(ServerRegion::Jp, server_config.clone());

        let mut clients = HashMap::new();
        if include_client {
            let client = SekaiClient::new(
                ServerRegion::Jp,
                server_config,
                None,
                None,
                SekaiClient::build_http_client(None).unwrap(),
                None,
            )
            .await
            .unwrap();
            clients.insert(ServerRegion::Jp, Arc::new(client));
        }
        Arc::new(AppState {
            config,
            clients,
            routers: HashMap::new(),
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
        })
    }

    async fn json_body(response: Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[derive(Clone)]
    struct GameReply {
        login: Vec<u8>,
        game: Vec<u8>,
        /// Every request the game server received (logins included).
        hits: Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn game_handler(State(reply): State<GameReply>, uri: Uri) -> Response {
        reply.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if uri.path().contains("/auth") {
            return (
                StatusCode::OK,
                [("content-type", "application/octet-stream")],
                reply.login,
            )
                .into_response();
        }
        if uri.path().starts_with("/api/") {
            return (
                StatusCode::OK,
                [("content-type", "application/octet-stream")],
                reply.game,
            )
                .into_response();
        }
        (
            StatusCode::OK,
            [("content-type", "image/png")],
            vec![1, 2, 3],
        )
            .into_response()
    }

    async fn initialized_state(
        root: &std::path::Path,
    ) -> (Arc<AppState>, tokio::task::JoinHandle<()>) {
        let (state, server, _) = initialized_state_with(root, false).await;
        (state, server)
    }

    /// A node serving JP from a local game stand-in; `standby` makes JP a
    /// standby region (`account_sync.receive`) that holds no account until
    /// one is pushed. Also returns the stand-in's request counter.
    async fn initialized_state_with(
        root: &std::path::Path,
        standby: bool,
    ) -> (
        Arc<AppState>,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
        let app = Router::new().fallback(game_handler).with_state(GameReply {
            hits: hits.clone(),
            login: cryptor
                .pack(&serde_json::json!({
                    "sessionToken": "token",
                    "dataVersion": "data",
                    "assetVersion": "asset",
                    "assetHash": "hash"
                }))
                .unwrap(),
            game: cryptor.pack(&serde_json::json!({"ok": true})).unwrap(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut app_state = (*state(root, false).await).clone();
        let server_config = app_state.config.servers.get_mut(&ServerRegion::Jp).unwrap();
        server_config.api_url = format!("http://{address}");
        server_config.account_sync.receive = standby;
        std::fs::write(
            &server_config.version_path,
            r#"{"appVersion":"1","appHash":"h","dataVersion":"d","assetVersion":"a"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("accounts/account.json"),
            r#"{"userId":"1","deviceId":"device","credential":"credential"}"#,
        )
        .unwrap();
        let client = Arc::new(
            SekaiClient::new(
                ServerRegion::Jp,
                server_config.clone(),
                None,
                None,
                SekaiClient::build_http_client(None).unwrap(),
                None,
            )
            .await
            .unwrap(),
        );
        client.init().await.unwrap();
        app_state.clients.insert(ServerRegion::Jp, client);
        (Arc::new(app_state), server, hits)
    }

    #[test]
    fn auth_summary_names_capabilities_never_tokens() {
        let backend =
            |yaml: &str| -> crate::config::BackendConfig { serde_yaml::from_str(yaml).unwrap() };
        assert_eq!(
            auth_summary(&backend("{}")),
            "Internal API disabled (no backend.internal_token / internal_tokens)"
        );
        let line = auth_summary(&backend(
            "internal_token: legacy-secret\ninternal_tokens: {metrics: scrape-secret}",
        ));
        assert_eq!(
            line,
            "Internal API capabilities: game_relay=legacy account_push=legacy \
             app_identity=legacy master_read=legacy master_notify=legacy \
             egress_admin=legacy metrics=own+legacy"
        );
        let line = auth_summary(&backend("internal_tokens: {game_relay: r}"));
        assert!(line.contains("game_relay=own account_push=off"), "{line}");
        assert!(!line.contains("secret"));
    }

    #[test]
    fn builds_error_envelopes() {
        for error in [
            AppError::Unknown {
                status: 404,
                body: "missing".to_string(),
            },
            AppError::InvalidHttpStatus(418),
            AppError::NetworkError("down".to_string()),
        ] {
            let envelope = error_envelope(&error);
            assert!(!envelope.ok);
            let response = envelope_response(&envelope);
            assert_eq!(response.status(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn api_probe_stream_and_image_return_precise_precondition_errors() {
        let root = temp_dir();
        let missing = state(&root, false).await;
        let invalid_req = InternalApiRequest {
            server: "bad".to_string(),
            method: "GET".to_string(),
            path: "/x".to_string(),
            params: None,
            body: None,
        };
        let body = json_body(post_sekai_api(State(missing.clone()), Json(invalid_req)).await).await;
        assert_eq!(body["kind"], "invalid_server_region");

        let req = InternalApiRequest {
            server: "jp".to_string(),
            method: "GET".to_string(),
            path: "/x".to_string(),
            params: None,
            body: None,
        };
        let body = json_body(post_sekai_api(State(missing.clone()), Json(req)).await).await;
        assert_eq!(body["kind"], "no_client");

        let with_client = state(&root, true).await;
        let unsupported = InternalApiRequest {
            server: "jp".to_string(),
            method: "DELETE".to_string(),
            path: "/x".to_string(),
            params: None,
            body: None,
        };
        let body =
            json_body(post_sekai_api(State(with_client.clone()), Json(unsupported)).await).await;
        assert_eq!(body["kind"], "parse");

        let probe = post_login_probe(
            State(with_client.clone()),
            Json(LoginProbeRequest {
                server: "jp".to_string(),
            }),
        )
        .await;
        assert_eq!(json_body(probe).await["kind"], "no_account");
        let invalid_probe = post_login_probe(
            State(with_client.clone()),
            Json(LoginProbeRequest {
                server: "bad".to_string(),
            }),
        )
        .await;
        assert_eq!(
            json_body(invalid_probe).await["kind"],
            "invalid_server_region"
        );

        let stream = post_game_stream(
            State(with_client.clone()),
            Json(GameStreamRequest {
                server: "jp".to_string(),
                path: "/x".to_string(),
            }),
        )
        .await;
        assert_eq!(json_body(stream).await["kind"], "no_client");
        let image = post_sekai_image(
            State(with_client),
            Json(InternalImageRequest {
                server: "jp".to_string(),
                kind: ImageKind::CpMysekai,
                param1: "a".to_string(),
                param2: "b".to_string(),
            }),
        )
        .await;
        assert_eq!(json_body(image).await["kind"], "no_client");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn executes_successful_local_api_probe_stream_and_image_calls() {
        let root = temp_dir();
        let (state, server) = initialized_state(&root).await;
        for (method, body) in [
            ("GET".to_string(), None),
            ("POST".to_string(), Some(serde_json::json!({"x": 1}))),
        ] {
            let response = post_sekai_api(
                State(state.clone()),
                Json(InternalApiRequest {
                    server: "jp".to_string(),
                    method,
                    path: "/test".to_string(),
                    params: None,
                    body,
                }),
            )
            .await;
            let body = json_body(response).await;
            assert_eq!(body["ok"], true);
            assert_eq!(body["data"]["ok"], true);
        }

        let probe = post_login_probe(
            State(state.clone()),
            Json(LoginProbeRequest {
                server: "jp".to_string(),
            }),
        )
        .await;
        let body = json_body(probe).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["dataVersion"], "data");

        let stream = post_game_stream(
            State(state.clone()),
            Json(GameStreamRequest {
                server: "jp".to_string(),
                path: "/stream".to_string(),
            }),
        )
        .await;
        assert_eq!(stream.status(), StatusCode::OK);
        assert_eq!(stream.headers()["x-haruki-game-status"], "200");
        assert!(!to_bytes(stream.into_body(), usize::MAX)
            .await
            .unwrap()
            .is_empty());

        let image = post_sekai_image(
            State(state),
            Json(InternalImageRequest {
                server: "jp".to_string(),
                kind: ImageKind::CpMusicScore,
                param1: "a".to_string(),
                param2: "b".to_string(),
            }),
        )
        .await;
        assert_eq!(image.status(), StatusCode::OK);
        assert_eq!(image.headers()["content-type"], "application/octet-stream");
        assert_eq!(
            to_bytes(image.into_body(), usize::MAX).await.unwrap(),
            vec![1, 2, 3]
        );
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn call(app: &Router, method: &str, path: &str, body: serde_json::Value) -> Response {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer secret")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        app.clone().oneshot(req).await.unwrap()
    }

    // A standby holds the master's accounts logged out. A peer must not make
    // it log in or act for it (relay, probe, byte stream):
    // those are refused as `no_client`, which a caller's router takes as a
    // target fault and moves past. Pushes, app identity and the egress report
    // and switch still work, and the standby's own router still falls back to
    // its local client when the master does not answer.
    #[tokio::test]
    async fn standby_refuses_peer_game_calls_but_keeps_its_own_fallback() {
        use crate::telemetry::{names, testing};
        use std::sync::atomic::Ordering;
        let capture = testing::capture();
        let root = temp_dir();
        let (state, server, hits) = initialized_state_with(&root, true).await;
        let app = crate::api::create_router(state.clone());
        let client = state.clients[&ServerRegion::Jp].clone();
        assert_eq!(client.session_count(), 0, "nothing pushed yet");

        let pushed = call(
            &app,
            "POST",
            paths::ACCOUNTS,
            serde_json::json!({"server": "jp", "accounts": [
                {"userId": "1", "deviceId": "device", "credential": "credential"}
            ], "clear": false}),
        )
        .await;
        let body = json_body(pushed).await;
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["data"]["changed"], true);
        assert_eq!(client.session_count(), 1);

        let identity = call(
            &app,
            "POST",
            paths::APP_IDENTITY,
            serde_json::json!({"server": "jp", "appVersion": "2", "appHash": "h2"}),
        )
        .await;
        let body = json_body(identity).await;
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["data"]["appVersion"], "2");

        let refused = [
            (
                "POST",
                paths::SEKAI_API,
                serde_json::json!({"server": "jp", "method": "GET", "path": "/test"}),
            ),
            (
                "POST",
                paths::SEKAI_IMAGE,
                serde_json::json!({"server": "jp", "kind": "cp_music_score",
                    "param1": "a", "param2": "b"}),
            ),
            (
                "POST",
                paths::LOGIN_PROBE,
                serde_json::json!({"server": "jp"}),
            ),
            (
                "POST",
                paths::GAME_STREAM,
                serde_json::json!({"server": "jp", "path": "/stream"}),
            ),
        ];
        for (method, path, body) in refused {
            let response = call(&app, method, path, body).await;
            assert_eq!(response.status(), StatusCode::OK, "{method} {path}");
            assert_eq!(response.headers()["content-type"], "application/json");
            let body = json_body(response).await;
            assert_eq!(body["ok"], false, "{method} {path}");
            assert_eq!(body["kind"], "no_client", "{method} {path}");
            let message = body["message"].as_str().unwrap();
            assert!(message.contains("standby"), "{message}");
        }
        // The egress switch is the operator's control and logs nothing in:
        // it stays available, so a standby serving through a primary IP ban
        // can have its route held or moved without a restart.
        let switched = json_body(
            call(
                &app,
                "PUT",
                paths::EGRESS,
                serde_json::json!({"server": "jp", "hold": true}),
            )
            .await,
        )
        .await;
        assert_eq!(switched["ok"], true, "{switched}");
        assert!(client.egress_status().hold, "the switch was applied");
        let report =
            json_body(call(&app, "GET", paths::EGRESS, serde_json::Value::Null).await).await;
        assert_eq!(report["ok"], true);
        assert_eq!(report["data"]["jp"]["sessions"], 1);
        assert_eq!(
            capture.counter(
                names::INTERNAL_STANDBY_REFUSALS,
                &[("region", "jp"), ("endpoint", "sekai_api")]
            ),
            1
        );
        assert_eq!(
            capture.counter(names::INTERNAL_STANDBY_REFUSALS, &[("region", "jp")]),
            4
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing reached the game");

        // A caller that (wrongly) routes to the standby fails over past it.
        let standby_url = crate::test_support::serve(app.clone()).await;
        let (other_url, other_hits) =
            crate::test_support::fake_peer(serde_json::json!({"from": "other"})).await;
        let upstream = |url: &str, name: &str, priority| crate::config::UpstreamConfig {
            url: url.to_string(),
            token: "secret".to_string(),
            priority,
            name: name.to_string(),
        };
        let caller = crate::upstream::RegionRouter::new(
            ServerRegion::Jp,
            None,
            &[
                upstream(&standby_url, "standby", 0),
                upstream(&other_url, "other", 1),
            ],
            crate::upstream::build_internal_http_client().unwrap(),
        )
        .unwrap();
        let (data, _) = caller.get_game_api("/test", None).await.unwrap();
        assert_eq!(data["from"], "other");
        assert_eq!(other_hits.load(Ordering::SeqCst), 1);
        assert_eq!(caller.status()[0].consecutive_failures, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 0, "the standby did not log in");

        // The standby's own router: the master does not answer, so the call
        // falls back to the local client, which logs in on first use.
        let dead_master = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let own = crate::upstream::RegionRouter::new(
            ServerRegion::Jp,
            Some((client.clone(), 10)),
            &[upstream(&dead_master, "master", 0)],
            crate::upstream::build_internal_http_client().unwrap(),
        )
        .unwrap();
        let (data, _) = own.get_game_api("/test", None).await.unwrap();
        assert_eq!(data["ok"], true);
        assert!(
            hits.load(Ordering::SeqCst) >= 2,
            "a login and the call itself, on the standby's own fallback"
        );
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn serves_version_and_reports_version_failures() {
        let root = temp_dir();
        let state = state(&root, false).await;
        let response = get_master_version(State(state.clone()), Path("bad".to_string())).await;
        assert_eq!(json_body(response).await["kind"], "invalid_server_region");
        let response = get_master_version(State(state.clone()), Path("tw".to_string())).await;
        assert_eq!(json_body(response).await["kind"], "not_found");

        let response = get_master_version(State(state.clone()), Path("jp".to_string())).await;
        assert_eq!(json_body(response).await["kind"], "io");
        std::fs::write(root.join("version.json"), "invalid").unwrap();
        let response = get_master_version(State(state.clone()), Path("jp".to_string())).await;
        assert_eq!(json_body(response).await["kind"], "parse");
        std::fs::write(
            root.join("version.json"),
            r#"{"appVersion":"1","appHash":"h","dataVersion":"d","assetVersion":"a"}"#,
        )
        .unwrap();
        let response = get_master_version(State(state), Path("jp".to_string())).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["appVersion"], "1");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn sha256_hex(data: &[u8]) -> String {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(data))
    }

    // The egress endpoints are the operator's view and switch: state for every
    // local region, a named switch that takes effect without a restart, and
    // the same auth gate as every other internal route.
    #[tokio::test]
    async fn egress_endpoints_report_and_switch_routes() {
        let root = temp_dir();
        let mut config: Config =
            serde_yaml::from_str("backend:\n  internal_token: secret").unwrap();
        let mut server_config: ServerConfig = serde_yaml::from_str(
            "egress: [{name: direct, url: ''}, {name: relay, url: 'http://127.0.0.1:9'}]",
        )
        .unwrap();
        server_config.aes_key_hex = KEY.to_string();
        server_config.aes_iv_hex = IV.to_string();
        server_config.version_path = root.join("version.json").to_string_lossy().into_owned();
        config
            .servers
            .insert(ServerRegion::Cn, server_config.clone());
        let client = SekaiClient::new(
            ServerRegion::Cn,
            server_config,
            None,
            None,
            SekaiClient::build_http_client(None).unwrap(),
            None,
        )
        .await
        .unwrap();
        let state = Arc::new(AppState {
            config,
            clients: HashMap::from([(ServerRegion::Cn, Arc::new(client))]),
            routers: HashMap::new(),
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
        });

        let body = json_body(get_egress(State(state.clone())).await).await;
        let cn = &body["data"]["cn"];
        assert_eq!(cn["active"], "direct");
        assert_eq!(cn["primary"], true);
        assert_eq!(cn["routes"], serde_json::json!(["direct", "relay"]));
        assert_eq!(cn["sessions"], 0);

        let put = |server: &str, egress: Option<&str>, hold: Option<bool>| {
            put_egress(
                State(state.clone()),
                Json(EgressSwitchRequest {
                    server: server.to_string(),
                    egress: egress.map(str::to_string),
                    hold,
                }),
            )
        };
        let body = json_body(put("cn", Some("relay"), Some(true)).await).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["data"]["active"], "relay");
        assert_eq!(body["data"]["hold"], true);
        assert_eq!(body["data"]["switches"], 1);

        let body = json_body(put("cn", None, Some(false)).await).await;
        assert_eq!(body["data"]["active"], "relay");
        assert_eq!(body["data"]["hold"], false);

        assert_eq!(
            json_body(put("cn", Some("nope"), None).await).await["kind"],
            "not_found"
        );
        assert_eq!(
            json_body(put("cn", None, None).await).await["kind"],
            "parse"
        );
        assert_eq!(
            json_body(put("jp", Some("relay"), None).await).await["kind"],
            "no_client"
        );
        assert_eq!(
            json_body(put("mars", Some("relay"), None).await).await["kind"],
            "invalid_server_region"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn app_identity_webhook_persists_and_refreshes_login_headers() {
        let root = temp_dir();
        let (state, server) = initialized_state(&root).await;
        let jp = state.clients.get(&ServerRegion::Jp).unwrap().clone();
        assert_eq!(jp.version().app_version, "1");

        let call = |server: &str, version: &str, hash: &str| {
            post_app_identity(
                State(state.clone()),
                Json(AppIdentityRequest {
                    server: server.to_string(),
                    app_version: version.to_string(),
                    app_hash: hash.to_string(),
                }),
            )
        };
        let body = json_body(call("jp", "2.0.0", "new-hash").await).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["data"]["changed"], true);
        assert_eq!(body["data"]["appVersion"], "2.0.0");
        let on_disk: serde_json::Value =
            sonic_rs::from_slice(&std::fs::read(root.join("version.json")).unwrap()).unwrap();
        assert_eq!(on_disk["appVersion"], "2.0.0");
        assert_eq!(on_disk["appHash"], "new-hash");
        assert_eq!(on_disk["dataVersion"], "d", "other fields untouched");
        // The running client reloaded its headers without a restart.
        assert_eq!(jp.version().app_version, "2.0.0");
        assert_eq!(jp.version().app_hash, "new-hash");

        // Same identity again: no change; partial updates keep the other field.
        assert_eq!(
            json_body(call("jp", "2.0.0", "new-hash").await).await["data"]["changed"],
            false
        );
        let body = json_body(call("jp", "", "only-hash").await).await;
        assert_eq!(body["data"]["appVersion"], "2.0.0");
        assert_eq!(body["data"]["appHash"], "only-hash");
        assert_eq!(json_body(call("jp", "", "").await).await["kind"], "parse");
        assert_eq!(
            json_body(call("xx", "1", "h").await).await["kind"],
            "invalid_server_region"
        );
        assert_eq!(
            json_body(call("kr", "1", "h").await).await["kind"],
            "not_found"
        );
        // A missing or corrupt version file is never replaced by a stub.
        std::fs::write(root.join("version.json"), "{").unwrap();
        assert_eq!(json_body(call("jp", "9", "h").await).await["kind"], "parse");
        assert_eq!(
            std::fs::read_to_string(root.join("version.json")).unwrap(),
            "{"
        );
        std::fs::remove_file(root.join("version.json")).unwrap();
        assert_eq!(json_body(call("jp", "9", "h").await).await["kind"], "io");
        assert!(!root.join("version.json").exists());
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn serves_master_manifest_with_cached_digests() {
        let root = temp_dir();
        let state = state(&root, false).await;
        // No version file yet: manifest still lists files with empty identity.
        std::fs::write(root.join("master/cards.json"), "[1]").unwrap();
        std::fs::write(root.join("master/.tmp.json"), "[]").unwrap();
        std::fs::write(root.join("master/note.txt"), "x").unwrap();
        let response = get_master_manifest(State(state.clone()), Path("jp".to_string())).await;
        assert_eq!(json_body(response).await["kind"], "io");

        std::fs::write(
            root.join("version.json"),
            r#"{"appVersion":"5.6.0","appHash":"h","dataVersion":"5.6.1.11","assetVersion":"5.6.1.10","cdnVersion":0}"#,
        )
        .unwrap();
        let response = get_master_manifest(State(state.clone()), Path("jp".to_string())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["server"], "jp");
        assert_eq!(body["appVersion"], "5.6.0");
        assert_eq!(body["dataVersion"], "5.6.1.11");
        assert_eq!(body["files"].as_array().unwrap().len(), 1);
        assert_eq!(body["files"][0]["name"], "cards.json");
        assert_eq!(body["files"][0]["size"], 3);
        assert_eq!(body["files"][0]["sha256"], sha256_hex(b"[1]"));
        assert_eq!(body["contentHash"].as_str().unwrap().len(), 64);
        assert!(
            body.get("gitCommit").is_none(),
            "temp dir is not a git repo"
        );
        // Inside a repository the manifest pins HEAD.
        let repo = root.join("master");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "add",
            "-A",
        ]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "x",
        ]);
        let response = get_master_manifest(State(state.clone()), Path("jp".to_string())).await;
        assert_eq!(
            json_body(response).await["gitCommit"]
                .as_str()
                .unwrap()
                .len(),
            40
        );

        // A rewritten file (new size) is re-hashed; an untouched one is served
        // from the cache.
        std::fs::write(root.join("master/cards.json"), "[1,2]").unwrap();
        let cards = root.join("master/cards.json");
        let meta = std::fs::metadata(&cards).unwrap();
        let fresh = file_sha256(&cards, &meta).unwrap();
        assert_eq!(fresh, sha256_hex(b"[1,2]"));
        assert_eq!(file_sha256(&cards, &meta).unwrap(), fresh);

        let missing = get_master_manifest(State(state), Path("kr".to_string())).await;
        assert_eq!(json_body(missing).await["kind"], "not_found");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn builds_and_streams_master_tar() {
        let root = temp_dir();
        let state = state(&root, false).await;
        let out = root.join("direct.tar");
        assert!(matches!(
            build_master_tar(
                root.join("master").to_str().unwrap(),
                root.join("version.json").to_str().unwrap(),
                &out
            ),
            Err(AppError::NotFound(_))
        ));

        std::fs::write(root.join("master/data.json"), "[]").unwrap();
        std::fs::write(root.join("master/.hidden.json"), "[]").unwrap();
        std::fs::write(root.join("master/note.txt"), "ignored").unwrap();
        std::fs::write(root.join("version.json"), "{}").unwrap();
        build_master_tar(
            root.join("master").to_str().unwrap(),
            root.join("version.json").to_str().unwrap(),
            &out,
        )
        .unwrap();
        assert!(out.metadata().unwrap().len() > 0);

        let response = get_master_bundle(State(state), Path("jp".to_string())).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/x-tar");
        assert!(!to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn master_updated_validates_region_and_sync_configuration() {
        let root = temp_dir();
        let state = state(&root, false).await;
        let invalid = post_master_updated(
            State(state.clone()),
            Json(MasterUpdatedNotice {
                server: "bad".to_string(),
                data_version: String::new(),
            }),
        )
        .await;
        assert_eq!(json_body(invalid).await["kind"], "invalid_server_region");
        let missing = post_master_updated(
            State(state),
            Json(MasterUpdatedNotice {
                server: "jp".to_string(),
                data_version: "1".to_string(),
            }),
        )
        .await;
        assert_eq!(json_body(missing).await["kind"], "not_found");
        std::fs::remove_dir_all(root).unwrap();
    }
}
