//! The version file (`servers.<region>.version_path`) on disk: the writes
//! [`super::version_state::VersionState`] performs. Nothing else writes the
//! file; callers go through `VersionState::apply`.

use std::path::Path;

use tracing::{info, warn};

use crate::config::ServerRegion;
use crate::error::AppError;
use sekai_core::fs::is_safe_path_component;
use sekai_core::version::{cmp_version, effective_app_version, AppIdentity, VersionInfo};

/// Overwrite the appVersion/appHash fields of the version file at `path`
/// with `app` (non-empty fields only; appVersion through
/// [`effective_app_version`] with the region's `pin_patch_to_zero`).
/// Returns whether the file changed. `VersionState` calls it under the
/// region's version lock for an authoritative identity (`VersionEvent::Pushed`:
/// `POST /internal/app-identity`, the registry's `PUT /v1/app`) and for an
/// adoption [`adopt_peer_app_identity`] allowed.
pub(crate) async fn persist_app_identity(
    pin_patch_to_zero: bool,
    path: &str,
    app: &AppIdentity,
) -> Result<bool, AppError> {
    // A partial identity must never replace a missing or unreadable version
    // file with a two-field stub: refuse and leave the file untouched.
    let data = tokio::fs::read(path)
        .await
        .map_err(|e| AppError::IoError(format!("version file {path}: {e}")))?;
    let mut existing: serde_json::Map<String, serde_json::Value> = sonic_rs::from_slice(&data)
        .map_err(|e| AppError::ParseError(format!("version file {path}: {e}")))?;
    let mut changed = false;
    if !app.app_version.trim().is_empty() {
        let version = effective_app_version(pin_patch_to_zero, &app.app_version);
        if existing.get("appVersion").and_then(|v| v.as_str()) != Some(version.as_str()) {
            existing.insert("appVersion".to_string(), serde_json::Value::String(version));
            changed = true;
        }
    }
    if !app.app_hash.trim().is_empty()
        && existing.get("appHash").and_then(|v| v.as_str()) != Some(app.app_hash.as_str())
    {
        existing.insert(
            "appHash".to_string(),
            serde_json::Value::String(app.app_hash.clone()),
        );
        changed = true;
    }
    if !changed {
        return Ok(false);
    }
    if let Some(parent) = Path::new(path).parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let json =
        sonic_rs::to_string_pretty(&existing).map_err(|e| AppError::ParseError(e.to_string()))?;
    sekai_core::fs::write_file_atomic(Path::new(path), json.as_bytes()).await?;
    Ok(true)
}

/// Whether another node's app identity may replace this node's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdoptDecision {
    /// Newer appVersion, nothing recorded locally yet, or the same appVersion
    /// with a different appHash.
    Adopt,
    /// Already the same identity (or nothing to take).
    Unchanged,
    /// Older appVersion: never roll back.
    Older,
    /// No appVersion to compare, or one side does not parse.
    Incomparable,
}

/// Decide whether `incoming` (a peer's identity, appVersion already through
/// the region's patch pin) may replace `local`. Only the app-identity push
/// and the registry's `PUT /v1/app` set an identity unconditionally; a peer's
/// copy can be stale (a push reaches the owner first), so adoption only moves
/// forward. The same appVersion with another appHash is adopted: both copies
/// come from the same authority for that version, and the peer's is the one a
/// login (or the owner's) actually used.
pub(crate) fn adopt_decision(local: &AppIdentity, incoming: &AppIdentity) -> AdoptDecision {
    let (local_version, local_hash) = (local.app_version.trim(), local.app_hash.trim());
    let (version, hash) = (incoming.app_version.trim(), incoming.app_hash.trim());
    if version.is_empty() {
        // A bare appHash cannot be placed against a version: only fill a gap.
        return if !hash.is_empty() && local_hash.is_empty() {
            AdoptDecision::Adopt
        } else if hash.is_empty() || hash == local_hash {
            AdoptDecision::Unchanged
        } else {
            AdoptDecision::Incomparable
        };
    }
    if local_version.is_empty() {
        return AdoptDecision::Adopt;
    }
    match cmp_version(version, local_version) {
        Ok(std::cmp::Ordering::Greater) => AdoptDecision::Adopt,
        Ok(std::cmp::Ordering::Less) => AdoptDecision::Older,
        Ok(std::cmp::Ordering::Equal) if !hash.is_empty() && hash != local_hash => {
            AdoptDecision::Adopt
        }
        Ok(std::cmp::Ordering::Equal) => AdoptDecision::Unchanged,
        Err(_) => AdoptDecision::Incomparable,
    }
}

/// Adopt a peer's app identity (`source` names it in the log: the account
/// node, the owner) into the version file at `path` when [`adopt_decision`]
/// allows it. Returns whether the file changed. `VersionState` calls it under
/// the region's version lock (`VersionEvent::OwnerAdopt`) and re-applies the
/// file on `true`.
pub(crate) async fn adopt_peer_app_identity(
    region: ServerRegion,
    pin_patch_to_zero: bool,
    path: &str,
    incoming: &AppIdentity,
    source: &str,
) -> Result<bool, AppError> {
    let data = tokio::fs::read(path)
        .await
        .map_err(|e| AppError::IoError(format!("version file {path}: {e}")))?;
    let local: serde_json::Map<String, serde_json::Value> = sonic_rs::from_slice(&data)
        .map_err(|e| AppError::ParseError(format!("version file {path}: {e}")))?;
    let field = |key: &str| {
        local
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let local = AppIdentity {
        app_version: effective_app_version(pin_patch_to_zero, &field("appVersion")),
        app_hash: field("appHash"),
    };
    let incoming = AppIdentity {
        app_version: effective_app_version(pin_patch_to_zero, incoming.app_version.trim()),
        app_hash: incoming.app_hash.trim().to_string(),
    };
    let short = |hash: &str| hash.chars().take(16).collect::<String>();
    let region_name = region.as_str().to_uppercase();
    match adopt_decision(&local, &incoming) {
        AdoptDecision::Adopt => {
            let changed = persist_app_identity(pin_patch_to_zero, path, &incoming).await?;
            if changed {
                info!(
                    "{} Adopting {} app identity: appVersion {} -> {}, appHash {} -> {}",
                    region_name,
                    source,
                    local.app_version,
                    incoming.app_version,
                    short(&local.app_hash),
                    short(&incoming.app_hash)
                );
            }
            Ok(changed)
        }
        AdoptDecision::Unchanged => Ok(false),
        AdoptDecision::Older => {
            warn!(
                "{} Keeping appVersion {}: {} reports the older {} (never downgraded by a peer)",
                region_name, local.app_version, source, incoming.app_version
            );
            Ok(false)
        }
        AdoptDecision::Incomparable => {
            warn!(
                "{} Keeping app identity {} ({}): {} reports {:?} ({}), not comparable",
                region_name,
                local.app_version,
                short(&local.app_hash),
                source,
                incoming.app_version,
                short(&incoming.app_hash)
            );
            Ok(false)
        }
    }
}

/// Merge `version` into the on-disk version file at `path` and write it
/// atomically, plus a `<dataVersion>.json` snapshot next to it. `VersionState`
/// calls it under the region's version lock (`VersionEvent::Published`: the
/// master updater's own download, the master syncer's pulled bundle).
pub(crate) async fn persist_version_file(
    region: ServerRegion,
    pin_patch_to_zero: bool,
    path: &str,
    version: &VersionInfo,
) -> Result<VersionInfo, crate::error::AppError> {
    if let Some(parent) = Path::new(path).parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut existing: serde_json::Map<String, serde_json::Value> = if Path::new(path).exists() {
        let data = tokio::fs::read(path).await?;
        sonic_rs::from_slice(&data).unwrap_or_default()
    } else {
        serde_json::Map::new()
    };
    let merged_version = merge_version_state(region, pin_patch_to_zero, &mut existing, version);
    let json = sonic_rs::to_string_pretty(&existing)
        .map_err(|e| crate::error::AppError::ParseError(e.to_string()))?;
    sekai_core::fs::write_file_atomic(Path::new(path), json.as_bytes()).await?;
    // The versioned snapshot filename embeds a server-supplied string; refuse
    // anything that could escape the version directory.
    if is_safe_path_component(&merged_version.data_version) {
        let dir = Path::new(path).parent().unwrap_or(Path::new("."));
        let versioned_path = dir.join(format!("{}.json", merged_version.data_version));
        sekai_core::fs::write_file_atomic(&versioned_path, json.as_bytes()).await?;
    } else {
        warn!(
            "{} Skipping versioned snapshot: dataVersion {:?} is not a safe filename",
            region.as_str().to_uppercase(),
            merged_version.data_version
        );
    }
    Ok(merged_version)
}

pub(crate) fn non_empty_or_existing(
    incoming: &str,
    existing: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> String {
    if !incoming.trim().is_empty() {
        return incoming.to_string();
    }
    existing
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_default()
        .to_string()
}

pub(crate) fn existing_or_non_empty(
    existing: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    fallback: &str,
) -> String {
    existing
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            if fallback.trim().is_empty() {
                ""
            } else {
                fallback
            }
        })
        .to_string()
}

pub(crate) fn merge_version_state(
    region: ServerRegion,
    pin_patch_to_zero: bool,
    existing: &mut serde_json::Map<String, serde_json::Value>,
    incoming: &VersionInfo,
) -> VersionInfo {
    // The app-identity webhook owns these two fields, so the on-disk values win unless
    // they are empty. appVersion still goes through the region's patch pin.
    let app_version = effective_app_version(
        pin_patch_to_zero,
        &existing_or_non_empty(existing, "appVersion", &incoming.app_version),
    );
    let app_hash = existing_or_non_empty(existing, "appHash", &incoming.app_hash);
    let data_version = non_empty_or_existing(&incoming.data_version, existing, "dataVersion");
    let asset_version = non_empty_or_existing(&incoming.asset_version, existing, "assetVersion");
    // Nuverse legitimately returns an empty assetHash. CP servers do not, so an
    // empty CP value is treated as missing and preserves the previous hash.
    let asset_hash = if super::protocol::for_region(region).empty_asset_hash_is_valid() {
        incoming.asset_hash.clone()
    } else {
        non_empty_or_existing(&incoming.asset_hash, existing, "assetHash")
    };
    let cdn_version = if incoming.cdn_version > 0 {
        incoming.cdn_version
    } else {
        existing
            .get("cdnVersion")
            .and_then(|value| value.as_i64())
            .and_then(|value| i32::try_from(value).ok())
            .filter(|value| *value > 0)
            .unwrap_or_default()
    };

    existing.insert(
        "appVersion".to_string(),
        serde_json::Value::String(app_version.clone()),
    );
    existing.insert(
        "appHash".to_string(),
        serde_json::Value::String(app_hash.clone()),
    );
    existing.insert(
        "dataVersion".to_string(),
        serde_json::Value::String(data_version.clone()),
    );
    existing.insert(
        "assetVersion".to_string(),
        serde_json::Value::String(asset_version.clone()),
    );
    existing.insert(
        "assetHash".to_string(),
        serde_json::Value::String(asset_hash.clone()),
    );
    existing.insert(
        "cdnVersion".to_string(),
        serde_json::Value::Number(cdn_version.into()),
    );

    VersionInfo {
        app_version,
        app_hash,
        data_version,
        asset_version,
        asset_hash,
        cdn_version,
    }
}
