//! Bodies of the `/internal` endpoints. Field names, field order and every
//! `skip_serializing_if` are wire format: nodes of different versions talk
//! to each other during every rollout. Only ever add optional fields.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

pub use sekai_core::manifest::{MasterManifest, MasterManifestFile, MasterUpdatedNotice};
pub use sekai_core::version::VersionInfo;

/// Request envelope for a peer node's `/internal/sekai-api` endpoint.
#[derive(Debug, Serialize, Deserialize)]
pub struct InternalApiRequest {
    pub server: String,
    /// "GET" or "POST".
    pub method: String,
    /// Game API path with the `{userId}` placeholder intact; the executing
    /// node substitutes its own account exactly as for a local call.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<HashMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<JsonValue>,
}

/// Response envelope from `/internal/sekai-api`, and the error envelope of
/// every other endpoint. Always carried on HTTP 200 when the node itself
/// functioned; any non-200 transport status is therefore unambiguously a
/// node-level fault and triggers failover.
#[derive(Debug, Serialize, Deserialize)]
pub struct InternalApiResponse {
    pub ok: bool,
    /// Game-server HTTP status (ok == true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Game response body (ok == true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<JsonValue>,
    /// Error kind tag (`sekai_core::ErrorKind` string; ok == false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl InternalApiResponse {
    /// A success carrying `data` and the game (or handler) status.
    pub fn data(status: Option<u16>, data: JsonValue) -> Self {
        Self {
            ok: true,
            status,
            data: Some(data),
            kind: None,
            message: None,
        }
    }

    /// A success carrying only a message (`/internal/master-updated`).
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            status: None,
            data: None,
            kind: None,
            message: Some(message.into()),
        }
    }

    /// An error envelope.
    pub fn error(kind: impl Into<String>, status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            status,
            data: None,
            kind: Some(kind.into()),
            message: Some(message.into()),
        }
    }
}

/// Request for a peer node's `POST /internal/login-probe`: run a login with the
/// executing node's own accounts and report the version metadata it yields.
/// Credentials and session tokens never leave the account node.
#[derive(Debug, Serialize, Deserialize)]
pub struct LoginProbeRequest {
    pub server: String,
}

/// Version metadata from a peer's login, mirroring the fields of a
/// LoginResponse that master production needs.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginProbeResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub data_version: String,
    #[serde(default)]
    pub asset_version: String,
    #[serde(default)]
    pub asset_hash: String,
    #[serde(default)]
    pub cdn_version: i32,
    #[serde(default)]
    pub suite_master_split_path: Vec<String>,
    /// The app identity the account node actually logged in with. The
    /// account node owns these (its version file is what the game accepted),
    /// so a master producer borrowing its accounts records them instead of
    /// its own possibly stale copy.
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub app_hash: String,
}

impl LoginProbeResponse {
    /// The failed probe: every version field present and empty.
    pub fn error(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            kind: Some(kind.into()),
            message: Some(message.into()),
            data_version: String::new(),
            asset_version: String::new(),
            asset_hash: String::new(),
            cdn_version: 0,
            suite_master_split_path: Vec::new(),
            app_version: String::new(),
            app_hash: String::new(),
        }
    }
}

/// Body of `POST /internal/app-identity`: the appVersion/appHash a region's
/// accounts must use from now on. Empty fields are left untouched.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppIdentityRequest {
    pub server: String,
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub app_hash: String,
}

/// `data` of a successful `POST /internal/app-identity`: whether the
/// version file changed and the identity it now holds.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppIdentityResult {
    pub changed: bool,
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub app_hash: String,
}

/// Body of `POST /internal/accounts`: the master's complete account set for
/// one region, as the raw JSON objects of its account files. Carries
/// credentials, so it is only ever sent to configured standby peers over the
/// private network and never logged.
#[derive(Serialize, Deserialize)]
pub struct AccountPushRequest {
    pub server: String,
    pub accounts: Vec<JsonValue>,
    /// Set with an empty `accounts` when the master's account directory is
    /// confirmed empty: the standby drops its stored set. An empty set
    /// without it is refused.
    #[serde(default)]
    pub clear: bool,
}

/// `data` of a successful `POST /internal/accounts`.
#[derive(Debug, Serialize, Deserialize)]
pub struct AccountPushResult {
    /// Whether the standby's stored set changed.
    #[serde(default)]
    pub changed: bool,
    /// Accounts in the pushed set.
    #[serde(default)]
    pub count: usize,
}

/// Request for a peer node's `POST /internal/game-stream`: execute an
/// authenticated game GET and relay the response body back untouched (still
/// encrypted) as an octet stream. The relay node's memory cost is O(chunk);
/// the caller owns decryption and decoding.
#[derive(Debug, Serialize, Deserialize)]
pub struct GameStreamRequest {
    pub server: String,
    pub path: String,
}

/// Image fetch kinds proxied through the router. Mirrors the SekaiClient image
/// methods; CP kinds combine `param1/param2` into one path, Nuverse takes
/// (user_id, index).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageKind {
    CpMysekai,
    CpProfileCardThumbnail,
    CpMusicScore,
    CpHousingThumbnail,
    NuverseHousingThumbnail,
    NuverseMysekai,
}

impl ImageKind {
    /// Whether the image's whole path is content hashes, so a copy fetched
    /// once cannot go stale: only the custom music score (two hashes). The
    /// thumbnails are keyed by a user hash and an object id (housing,
    /// profile card) that may survive an edit of the object.
    pub fn content_addressed(&self) -> bool {
        matches!(self, ImageKind::CpMusicScore)
    }

    /// Content type of a successful fetch. Never `application/json`, which is
    /// what lets the internal endpoint disambiguate bytes from an error
    /// envelope on the same 200 status.
    pub fn content_type(&self) -> &'static str {
        match self {
            ImageKind::CpMusicScore => "application/octet-stream",
            _ => "image/png",
        }
    }
}

/// Request envelope for a peer node's `POST /internal/sekai-image` endpoint.
#[derive(Debug, Serialize, Deserialize)]
pub struct InternalImageRequest {
    pub server: String,
    pub kind: ImageKind,
    pub param1: String,
    pub param2: String,
}

/// Body of `PUT /internal/egress`. `egress` names the route to make active;
/// `hold` (optional) turns automatic failback off (`true`) or back on
/// (`false`). Either may be sent alone.
#[derive(Debug, Serialize, Deserialize)]
pub struct EgressSwitchRequest {
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<bool>,
}

/// Decode a `GET /internal/master/{server}/version` body. Success is the
/// bare version file (it has no `ok` field); a failure is the error envelope
/// every `/internal` endpoint uses. A success wrapped in a data envelope is
/// accepted too, so a later revision may move to it without breaking this
/// reader.
pub fn decode_master_version(body: &[u8]) -> Result<VersionInfo, VersionBodyError> {
    let value: JsonValue =
        serde_json::from_slice(body).map_err(|e| VersionBodyError::Decode(e.to_string()))?;
    if value.get("ok").is_some() {
        let envelope: InternalApiResponse = serde_json::from_value(value)
            .map_err(|e| VersionBodyError::Decode(format!("envelope: {e}")))?;
        if !envelope.ok {
            return Err(VersionBodyError::Remote {
                kind: envelope.kind.unwrap_or_default(),
                status: envelope.status,
                message: envelope.message,
            });
        }
        let data = envelope
            .data
            .ok_or_else(|| VersionBodyError::Decode("success envelope without data".to_string()))?;
        return serde_json::from_value(data).map_err(|e| VersionBodyError::Decode(e.to_string()));
    }
    serde_json::from_value(value).map_err(|e| VersionBodyError::Decode(e.to_string()))
}

/// Why a version body did not yield a [`VersionInfo`].
#[derive(Debug, PartialEq, Eq)]
pub enum VersionBodyError {
    /// Not JSON, or JSON of neither shape.
    Decode(String),
    /// The owner answered an error envelope.
    Remote {
        kind: String,
        status: Option<u16>,
        message: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_bodies_of_both_shapes_decode() {
        let bare = br#"{"appVersion":"1","appHash":"h","dataVersion":"d","assetVersion":"a"}"#;
        assert_eq!(decode_master_version(bare).unwrap().data_version, "d");
        let wrapped = br#"{"ok":true,"status":200,"data":{"appVersion":"1","appHash":"h","dataVersion":"d2","assetVersion":"a"}}"#;
        assert_eq!(decode_master_version(wrapped).unwrap().data_version, "d2");
        let error = br#"{"ok":false,"kind":"io","message":"IO error: version file: gone"}"#;
        assert_eq!(
            decode_master_version(error).unwrap_err(),
            VersionBodyError::Remote {
                kind: "io".to_string(),
                status: None,
                message: Some("IO error: version file: gone".to_string()),
            }
        );
        // Before this reader an error envelope surfaced as a confusing
        // "missing field appVersion"; garbage is still a decode error.
        assert!(matches!(
            decode_master_version(b"not json"),
            Err(VersionBodyError::Decode(_))
        ));
        assert!(matches!(
            decode_master_version(br#"{"dataVersion":"d"}"#),
            Err(VersionBodyError::Decode(_))
        ));
        assert!(matches!(
            decode_master_version(br#"{"ok":true}"#),
            Err(VersionBodyError::Decode(_))
        ));
    }

    #[test]
    fn helper_envelopes_serialize_like_the_handlers_did() {
        assert_eq!(
            serde_json::to_string(&InternalApiResponse::message("sync triggered")).unwrap(),
            r#"{"ok":true,"message":"sync triggered"}"#
        );
        assert_eq!(
            serde_json::to_string(&InternalApiResponse::error("no_client", None, "m")).unwrap(),
            r#"{"ok":false,"kind":"no_client","message":"m"}"#
        );
        assert_eq!(
            serde_json::to_string(&InternalApiResponse::data(
                Some(200),
                serde_json::json!({"a": 1})
            ))
            .unwrap(),
            r#"{"ok":true,"status":200,"data":{"a":1}}"#
        );
        assert_eq!(
            serde_json::to_string(&AccountPushResult {
                changed: true,
                count: 2
            })
            .unwrap(),
            r#"{"changed":true,"count":2}"#
        );
        assert_eq!(
            serde_json::to_string(&AppIdentityResult {
                changed: false,
                app_version: "1".to_string(),
                app_hash: "h".to_string(),
            })
            .unwrap(),
            r#"{"changed":false,"appVersion":"1","appHash":"h"}"#
        );
        assert_eq!(
            serde_json::to_string(&MasterUpdatedNotice {
                server: "jp".to_string(),
                data_version: "1".to_string(),
            })
            .unwrap(),
            r#"{"server":"jp","dataVersion":"1"}"#
        );
    }
}
