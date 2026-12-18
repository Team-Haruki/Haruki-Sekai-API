//! Version identity of a region: the version file's shape, app identity and
//! dotted version ordering.

use serde::{Deserialize, Serialize};

use crate::CoreError;

/// A region's version file (`servers.<region>.version_path`), with the game's
/// own field names. Also embedded in master bundles.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VersionInfo {
    #[serde(rename = "appVersion")]
    pub app_version: String,
    #[serde(rename = "appHash")]
    pub app_hash: String,
    #[serde(rename = "dataVersion")]
    pub data_version: String,
    #[serde(rename = "assetVersion")]
    pub asset_version: String,
    #[serde(rename = "assetHash", default)]
    pub asset_hash: String,
    #[serde(rename = "cdnVersion", default)]
    pub cdn_version: i32,
}

/// The app identity a region's accounts log in with: what the registry
/// publishes (`GET /v1/app/{region}`) and what `POST /internal/app-identity`
/// accepts. Serialized with the game's own field names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    #[serde(rename = "appVersion", default)]
    pub app_version: String,
    #[serde(rename = "appHash", default)]
    pub app_hash: String,
}

/// The appVersion/appHash a login actually used, as reported by the account
/// node. Empty fields mean "unknown, keep what is on disk".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppIdentity {
    pub app_version: String,
    pub app_hash: String,
}

impl AppIdentity {
    pub fn is_known(&self) -> bool {
        !self.app_version.trim().is_empty() || !self.app_hash.trim().is_empty()
    }
}

/// The appVersion a region stores and sends. With `pin_patch_to_zero` (a
/// region's opt-in `pin_app_version_patch_to_zero`, off by default) a
/// three-part numeric version becomes `major.minor.0`. Without it, and for
/// anything that is not `x.y.z`, the version is kept as given.
pub fn effective_app_version(pin_patch_to_zero: bool, app_version: &str) -> String {
    if !pin_patch_to_zero {
        return app_version.to_string();
    }

    let segments: Vec<&str> = app_version.split('.').collect();
    if segments.len() != 3
        || segments
            .iter()
            .any(|segment| segment.parse::<u32>().is_err())
    {
        return app_version.to_string();
    }

    format!("{}.{}.0", segments[0], segments[1])
}

/// Whether `new_version` is strictly newer than `current_version`
/// ([`cmp_version`] order).
pub fn compare_version(new_version: &str, current_version: &str) -> Result<bool, CoreError> {
    Ok(cmp_version(new_version, current_version)? == std::cmp::Ordering::Greater)
}

/// Order two dotted numeric versions segment by segment (`x.y.z[.w]`,
/// missing trailing segments count as 0, so `6.5` == `6.5.0`). A segment that
/// is not a `u32` is a [`CoreError::Parse`].
pub fn cmp_version(a: &str, b: &str) -> Result<std::cmp::Ordering, CoreError> {
    let parse_segments = |v: &str| -> Result<Vec<u32>, CoreError> {
        v.trim()
            .split('.')
            .map(|s| {
                s.parse::<u32>().map_err(|e| {
                    CoreError::Parse(format!("Invalid version segment '{}': {}", s, e))
                })
            })
            .collect()
    };
    let a = parse_segments(a)?;
    let b = parse_segments(b)?;
    for i in 0..a.len().max(b.len()) {
        let ordering = a
            .get(i)
            .copied()
            .unwrap_or(0)
            .cmp(&b.get(i).copied().unwrap_or(0));
        if ordering != std::cmp::Ordering::Equal {
            return Ok(ordering);
        }
    }
    Ok(std::cmp::Ordering::Equal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_with_different_lengths() {
        assert!(compare_version("2.0", "1.9.9").unwrap());
        assert!(compare_version("1.2.1", "1.2").unwrap());
        assert!(!compare_version("1.2", "1.2.0").unwrap());
        assert!(!compare_version("1.1.9", "1.2").unwrap());
        assert!(compare_version("1.bad", "1.0").is_err());
        assert!(compare_version("1.0", "bad").is_err());
        assert_eq!(cmp_version(" 6.5 ", "6.5.0"), Ok(std::cmp::Ordering::Equal));
        assert_eq!(cmp_version("6.4.9", "6.5"), Ok(std::cmp::Ordering::Less));
    }

    #[test]
    fn invalid_segment_message() {
        let err = cmp_version("1.x", "1.0").unwrap_err();
        let CoreError::Parse(message) = err else {
            panic!("expected a parse error");
        };
        assert!(
            message.starts_with("Invalid version segment 'x': "),
            "{message}"
        );
    }

    #[test]
    fn pins_app_version_patch_to_zero_when_enabled() {
        assert_eq!(effective_app_version(true, "6.0.2"), "6.0.0");
        assert_eq!(effective_app_version(true, "3.4.99"), "3.4.0");
        assert_eq!(effective_app_version(true, "6.0.0"), "6.0.0");
    }

    #[test]
    fn preserves_unpinned_and_malformed_app_versions() {
        assert_eq!(effective_app_version(false, "6.0.2"), "6.0.2");
        assert_eq!(effective_app_version(false, "3.4.99"), "3.4.99");
        assert_eq!(effective_app_version(true, "6.0"), "6.0");
        assert_eq!(effective_app_version(true, "invalid"), "invalid");
        assert_eq!(effective_app_version(true, "6.0.x"), "6.0.x");
    }

    // The version file keeps the game's field names; assetHash and cdnVersion
    // may be absent (older files), appVersion..assetVersion may not.
    #[test]
    fn version_file_shape() {
        let v: VersionInfo = sonic_rs::from_str(
            r#"{"appVersion":"6.0.1","appHash":"h","dataVersion":"d","assetVersion":"a"}"#,
        )
        .unwrap();
        assert_eq!(v.app_version, "6.0.1");
        assert_eq!(v.asset_hash, "");
        assert_eq!(v.cdn_version, 0);
        assert!(sonic_rs::from_str::<VersionInfo>(r#"{"appVersion":"6.0.1"}"#).is_err());
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            r#"{"appVersion":"6.0.1","appHash":"h","dataVersion":"d","assetVersion":"a","assetHash":"","cdnVersion":0}"#
        );
        let app: AppInfo = serde_json::from_str("{}").unwrap();
        assert_eq!(app, AppInfo::default());
        assert!(!AppIdentity::default().is_known());
    }
}
