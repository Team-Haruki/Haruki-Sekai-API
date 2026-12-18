//! The single owner of a region's version identity: the version file
//! (`servers.<region>.version_path`), the state last applied from it and the
//! identity request headers (`X-App-Version`, `X-App-Hash`, `X-Data-Version`,
//! `X-Asset-Version`) a region's client sends.
//!
//! Every writer goes through [`VersionState::apply`] with a [`VersionEvent`]:
//! persist (the file, under the region's version lock) → apply (the applied
//! state and the headers) → notify (the headers' watch channel; a new app
//! identity also resets the attached client's login gate). The rules that
//! used to depend on callers picking the right mutator live here:
//!
//! - Only [`VersionEvent::Pushed`] (`POST /internal/app-identity`, the
//!   registry's `PUT /v1/app`) sets an app identity unconditionally, a
//!   downgrade included. A peer's identity ([`VersionEvent::OwnerAdopt`]) is
//!   adopted forward only ([`super::version_file::adopt_decision`])
//! - A game server's appVersion is never adopted: a login only ever supplies
//!   data/asset versions ([`VersionEvent::LoginSupplied`], headers only)
//! - Re-applying the file moves the data/asset headers only when the file's
//!   values changed since they were last applied: recoveries re-read the file
//!   on every 426, the file lags a data update by minutes, and a re-read must
//!   never take back versions a login supplied
//! - appVersion goes through the region's `pin_app_version_patch_to_zero`
//!   wherever it is stored or sent

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use tokio::sync::watch;
use tracing::info;

use super::egress::EgressPool;
use super::version_file::{adopt_peer_app_identity, persist_app_identity, persist_version_file};
use crate::config::{ServerConfig, ServerRegion};
use crate::error::AppError;
use sekai_core::version::{effective_app_version, AppIdentity, VersionInfo};

pub const APP_VERSION_HEADER: &str = "X-App-Version";
pub const APP_HASH_HEADER: &str = "X-App-Hash";
pub const DATA_VERSION_HEADER: &str = "X-Data-Version";
pub const ASSET_VERSION_HEADER: &str = "X-Asset-Version";

/// The identity request headers of a region, as the client sends them. A
/// header that is `None` has not been set yet (before the version file was
/// first read) and is not sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdentityHeaders {
    pub app_version: Option<String>,
    pub app_hash: Option<String>,
    pub data_version: Option<String>,
    pub asset_version: Option<String>,
}

impl IdentityHeaders {
    /// The header names, exactly as sent.
    pub const NAMES: [&'static str; 4] = [
        APP_VERSION_HEADER,
        APP_HASH_HEADER,
        DATA_VERSION_HEADER,
        ASSET_VERSION_HEADER,
    ];

    /// The headers that are set, as `(name, value)`.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &str)> + '_ {
        [
            (APP_VERSION_HEADER, &self.app_version),
            (APP_HASH_HEADER, &self.app_hash),
            (DATA_VERSION_HEADER, &self.data_version),
            (ASSET_VERSION_HEADER, &self.asset_version),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.as_deref().map(|value| (name, value)))
    }

    /// The value of the header named exactly `name`, when it is set.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.iter()
            .find(|(header, _)| *header == name)
            .map(|(_, value)| value)
    }

    fn slot_mut(&mut self, name: &str) -> Option<&mut Option<String>> {
        match name {
            APP_VERSION_HEADER => Some(&mut self.app_version),
            APP_HASH_HEADER => Some(&mut self.app_hash),
            DATA_VERSION_HEADER => Some(&mut self.data_version),
            ASSET_VERSION_HEADER => Some(&mut self.asset_version),
            _ => None,
        }
    }
}

/// The data/asset versions a login (or the Nuverse login metadata endpoint)
/// reported. Empty fields are not news.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DataVersions {
    pub data_version: String,
    pub asset_version: String,
}

/// Something that changes a region's version identity.
#[derive(Debug, Clone)]
pub enum VersionEvent {
    /// An authoritative app identity (`POST /internal/app-identity`, the
    /// registry's `PUT /v1/app`): written into the file unconditionally, a
    /// downgrade included (non-empty fields only; the file must exist), then
    /// the file is applied.
    Pushed(AppIdentity),
    /// A peer's app identity (the account node of a remote-account producer,
    /// a syncer's owner), adopted forward only: a newer appVersion, the same
    /// one with another appHash, or a value where the local one is empty. An
    /// adoption re-applies the file. `source` names the peer in the log.
    OwnerAdopt {
        identity: AppIdentity,
        source: &'static str,
    },
    /// The data/asset versions a login supplied: the headers only (never the
    /// file, never the applied state, never the app identity).
    LoginSupplied(DataVersions),
    /// A version-file state that was read from disk (426 recoveries, a file
    /// some other process wrote, such as a standby's external version
    /// writer). The app identity follows it; the data/asset headers follow it
    /// only when its values differ from the ones last applied.
    FileReread(VersionInfo),
    /// A newly produced or synced master version: merged into the file (the
    /// on-disk app identity wins unless empty) with a `<dataVersion>.json`
    /// snapshot next to it, then the merged state is applied.
    Published(VersionInfo),
}

/// What [`VersionState::apply`] did.
#[derive(Debug, Clone)]
pub struct Applied {
    /// Whether the version file was written with different content
    /// (`Published` always writes and reports `true`).
    pub file_changed: bool,
    /// Whether the applied app identity changed (the login gate was reset).
    pub identity_changed: bool,
    /// The applied version-file state afterwards.
    pub version: VersionInfo,
}

/// Why [`VersionState::apply`] failed.
#[derive(Debug)]
pub enum VersionError {
    /// The file was not written.
    Persist(AppError),
    /// The file was written (`file_changed` as in [`Applied`]) but could not
    /// be read back to apply it: the headers still carry the previous state.
    Apply { file_changed: bool, error: AppError },
}

impl VersionError {
    pub fn into_app_error(self) -> AppError {
        match self {
            Self::Persist(error) | Self::Apply { error, .. } => error,
        }
    }
}

impl std::fmt::Display for VersionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Persist(error) | Self::Apply { error, .. } => error.fmt(f),
        }
    }
}

impl std::error::Error for VersionError {}

impl From<VersionError> for AppError {
    fn from(error: VersionError) -> Self {
        error.into_app_error()
    }
}

/// A region's version identity. One per region and node: the region's client,
/// its master updater or syncer and the `/internal` app-identity endpoint
/// share it (`AppState::version_states`).
pub struct VersionState {
    region: ServerRegion,
    path: String,
    pin_patch_to_zero: bool,
    /// Serializes every write of the file and every apply.
    lock: tokio::sync::Mutex<()>,
    /// The version-file state last applied. It is the "before" side of the
    /// data/asset comparison, so only an apply sets it (reading the file
    /// does not).
    applied: Mutex<VersionInfo>,
    headers: watch::Sender<IdentityHeaders>,
    /// The login gate of the client this state belongs to, reset when the
    /// applied app identity changes. Unset on a node without a client for the
    /// region (a registry, a region served only through peers).
    gate: OnceLock<Arc<EgressPool>>,
}

impl VersionState {
    pub fn new(region: ServerRegion, path: &str, pin_patch_to_zero: bool) -> Self {
        Self {
            region,
            path: path.to_string(),
            pin_patch_to_zero,
            lock: tokio::sync::Mutex::new(()),
            applied: Mutex::new(VersionInfo::default()),
            headers: watch::Sender::new(IdentityHeaders::default()),
            gate: OnceLock::new(),
        }
    }

    /// The state of `config`'s `version_path` and patch pin.
    pub fn for_server(region: ServerRegion, config: &ServerConfig) -> Self {
        Self::new(
            region,
            &config.version_path,
            config.pin_app_version_patch_to_zero,
        )
    }

    pub fn region(&self) -> ServerRegion {
        self.region
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// Reset `gate` whenever the applied app identity changes: whatever the
    /// login gate concluded about the old identity no longer holds. A state
    /// belongs to one client; a second attach is refused (`false`).
    pub(crate) fn attach_gate(&self, gate: Arc<EgressPool>) -> bool {
        self.gate.set(gate).is_ok()
    }

    /// Whether a client is attached (its login gate): the region is served
    /// on this node, and a failed apply after a write is that client's
    /// error.
    pub fn has_client(&self) -> bool {
        self.gate.get().is_some()
    }

    /// Move the identity headers out of a region's configured `headers` into
    /// this state (unset ones only), so the identity is held in one place.
    /// A configured value is sent until the version file is first applied,
    /// which replaces it, exactly as when both lived in one map.
    pub(crate) fn take_configured_headers(&self, headers: &mut HashMap<String, String>) {
        let configured: Vec<(String, String)> = IdentityHeaders::NAMES
            .iter()
            .filter_map(|name| headers.remove(*name).map(|v| (name.to_string(), v)))
            .collect();
        if configured.is_empty() {
            return;
        }
        self.headers.send_if_modified(|current| {
            let mut modified = false;
            for (name, value) in configured {
                if let Some(slot) = current.slot_mut(&name) {
                    if slot.is_none() {
                        *slot = Some(value);
                        modified = true;
                    }
                }
            }
            modified
        });
    }

    /// The version-file state last applied.
    pub fn current(&self) -> VersionInfo {
        self.applied.lock().clone()
    }

    /// The identity headers as they are sent now.
    pub fn headers(&self) -> IdentityHeaders {
        self.headers.borrow().clone()
    }

    /// Run `f` on the current identity headers without copying them. Do not
    /// block or await inside `f`.
    pub fn with_headers<R>(&self, f: impl FnOnce(&IdentityHeaders) -> R) -> R {
        f(&self.headers.borrow())
    }

    /// The `X-Data-Version` header as it is sent now.
    pub fn data_version_header(&self) -> Option<String> {
        self.headers.borrow().data_version.clone()
    }

    /// Follow the identity headers: the receiver sees every change.
    pub fn subscribe(&self) -> watch::Receiver<IdentityHeaders> {
        self.headers.subscribe()
    }

    /// Read the version file. Changes nothing.
    pub async fn read_file(&self) -> Result<VersionInfo, AppError> {
        let data = tokio::fs::read(Path::new(&self.path))
            .await
            .map_err(|e| AppError::ParseError(format!("Failed to read version file: {}", e)))?;
        sonic_rs::from_slice(&data)
            .map_err(|e| AppError::ParseError(format!("Failed to parse version file: {}", e)))
    }

    /// Apply the version file for the first time (client start): every
    /// identity header takes the file's value, a configured one included.
    pub async fn load(&self) -> Result<VersionInfo, AppError> {
        let _guard = self.lock.lock().await;
        let mut version = self.read_file().await?;
        self.normalize_app_version(&mut version);
        *self.applied.lock() = version.clone();
        self.headers.send_if_modified(|headers| {
            let next = IdentityHeaders {
                app_version: Some(version.app_version.clone()),
                app_hash: Some(version.app_hash.clone()),
                data_version: Some(version.data_version.clone()),
                asset_version: Some(version.asset_version.clone()),
            };
            let modified = *headers != next;
            *headers = next;
            modified
        });
        Ok(version)
    }

    /// Read the version file and apply it ([`VersionEvent::FileReread`]).
    pub async fn reread(&self) -> Result<Applied, AppError> {
        let _guard = self.lock.lock().await;
        let version = self.read_file().await?;
        Ok(self.apply_locked(version))
    }

    /// Apply `event`: persist, then apply, then notify.
    pub async fn apply(&self, event: VersionEvent) -> Result<Applied, VersionError> {
        match event {
            VersionEvent::LoginSupplied(versions) => {
                self.apply_login_supplied(&versions);
                Ok(self.unchanged())
            }
            VersionEvent::FileReread(version) => {
                let _guard = self.lock.lock().await;
                Ok(self.apply_locked(version))
            }
            VersionEvent::Published(version) => {
                let _guard = self.lock.lock().await;
                let merged =
                    persist_version_file(self.region, self.pin_patch_to_zero, &self.path, &version)
                        .await
                        .map_err(VersionError::Persist)?;
                Ok(Applied {
                    file_changed: true,
                    ..self.apply_locked(merged)
                })
            }
            VersionEvent::Pushed(identity) => {
                let _guard = self.lock.lock().await;
                let changed = persist_app_identity(self.pin_patch_to_zero, &self.path, &identity)
                    .await
                    .map_err(VersionError::Persist)?;
                self.reapply_locked(changed).await
            }
            VersionEvent::OwnerAdopt { identity, source } => {
                let _guard = self.lock.lock().await;
                let changed = adopt_peer_app_identity(
                    self.region,
                    self.pin_patch_to_zero,
                    &self.path,
                    &identity,
                    source,
                )
                .await
                .map_err(VersionError::Persist)?;
                if !changed {
                    return Ok(self.unchanged());
                }
                self.reapply_locked(true).await
            }
        }
    }

    /// Put login-supplied data/asset versions into the headers (non-empty
    /// ones). The app identity headers are never touched here: an appVersion
    /// reported by a game server is never adopted.
    pub(crate) fn apply_login_supplied(&self, versions: &DataVersions) {
        self.headers.send_if_modified(|headers| {
            let mut modified = false;
            for (slot, value) in [
                (&mut headers.data_version, &versions.data_version),
                (&mut headers.asset_version, &versions.asset_version),
            ] {
                if !value.is_empty() && slot.as_deref() != Some(value.as_str()) {
                    *slot = Some(value.clone());
                    modified = true;
                }
            }
            modified
        });
        info!(
            "{} Updated version headers from login: dataVersion={}, assetVersion={}",
            self.region.as_str().to_uppercase(),
            versions.data_version,
            versions.asset_version
        );
    }

    /// Set identity headers directly, bypassing the file and every rule
    /// above. For the `bench_profile` diagnostic only; the service never
    /// calls it.
    pub fn override_headers_for_diagnostics(&self, overrides: &[(&str, String)]) {
        self.headers.send_modify(|headers| {
            for (name, value) in overrides {
                if let Some(slot) = headers.slot_mut(name) {
                    *slot = Some(value.clone());
                }
            }
        });
    }

    fn unchanged(&self) -> Applied {
        Applied {
            file_changed: false,
            identity_changed: false,
            version: self.current(),
        }
    }

    /// Re-read the file just written (lock held) and apply it.
    async fn reapply_locked(&self, file_changed: bool) -> Result<Applied, VersionError> {
        let version = self
            .read_file()
            .await
            .map_err(|error| VersionError::Apply {
                file_changed,
                error,
            })?;
        Ok(Applied {
            file_changed,
            ..self.apply_locked(version)
        })
    }

    fn normalize_app_version(&self, version: &mut VersionInfo) {
        let effective = effective_app_version(self.pin_patch_to_zero, &version.app_version);
        if effective != version.app_version {
            info!(
                "{} Normalized appVersion {} to {}",
                self.region.as_str().to_uppercase(),
                version.app_version,
                effective
            );
            version.app_version = effective;
        }
    }

    /// Make a version-file state the applied state and the headers (lock
    /// held). The app identity always follows it. The data/asset headers
    /// follow it only when its values differ from the ones last applied, or
    /// the header is not set yet: a login may have supplied newer ones than
    /// a file the master pipeline has not caught up on, and re-applying an
    /// unchanged file would take them back (restarting the 426/relogin cycle
    /// for every call in flight).
    fn apply_locked(&self, mut version: VersionInfo) -> Applied {
        self.normalize_app_version(&mut version);
        let previous = std::mem::replace(&mut *self.applied.lock(), version.clone());
        let identity_changed =
            previous.app_version != version.app_version || previous.app_hash != version.app_hash;
        if identity_changed {
            if let Some(gate) = self.gate.get() {
                gate.reset_gate();
            }
        }
        let data_changed = previous.data_version != version.data_version
            || previous.asset_version != version.asset_version;
        self.headers.send_if_modified(|headers| {
            let before = headers.clone();
            headers.app_version = Some(version.app_version.clone());
            headers.app_hash = Some(version.app_hash.clone());
            for (slot, value) in [
                (&mut headers.data_version, &version.data_version),
                (&mut headers.asset_version, &version.asset_version),
            ] {
                if data_changed || slot.is_none() {
                    *slot = Some(value.clone());
                }
            }
            *headers != before
        });
        Applied {
            file_changed: false,
            identity_changed,
            version,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"{"appVersion":"6.5.0","appHash":"h1","dataVersion":"d1","assetVersion":"a1","assetHash":"","cdnVersion":5}"#;

    fn temp_state(region: ServerRegion) -> (VersionState, std::path::PathBuf) {
        let root =
            std::env::temp_dir().join(format!("haruki_version_state_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("version.json");
        std::fs::write(&path, FILE).unwrap();
        (
            VersionState::new(region, &path.to_string_lossy(), false),
            root,
        )
    }

    fn identity(version: &str, hash: &str) -> AppIdentity {
        AppIdentity {
            app_version: version.to_string(),
            app_hash: hash.to_string(),
        }
    }

    fn on_disk(state: &VersionState) -> VersionInfo {
        sonic_rs::from_slice(&std::fs::read(state.path()).unwrap()).unwrap()
    }

    fn sent(state: &VersionState) -> [Option<String>; 4] {
        let h = state.headers();
        [h.app_version, h.app_hash, h.data_version, h.asset_version]
    }

    fn some(values: [&str; 4]) -> [Option<String>; 4] {
        values.map(|v| Some(v.to_string()))
    }

    #[tokio::test]
    async fn load_sets_every_header_and_replaces_configured_ones() {
        let (state, root) = temp_state(ServerRegion::Jp);
        let mut configured = HashMap::from([
            ("X-App-Version".to_string(), "configured".to_string()),
            ("X-Unity-Version".to_string(), "2022".to_string()),
        ]);
        state.take_configured_headers(&mut configured);
        assert_eq!(
            configured.keys().collect::<Vec<_>>(),
            ["X-Unity-Version"],
            "identity headers leave the generic map"
        );
        assert_eq!(state.headers().get("X-App-Version"), Some("configured"));
        assert_eq!(state.headers().get("X-Data-Version"), None, "not set yet");

        let loaded = state.load().await.unwrap();
        assert_eq!(loaded.app_version, "6.5.0");
        assert_eq!(sent(&state), some(["6.5.0", "h1", "d1", "a1"]));
        assert_eq!(state.current().cdn_version, 5);
        std::fs::remove_dir_all(root).unwrap();
    }

    // The 426 incident rule: a re-read of a file that has not changed must
    // not take back data/asset versions a relogin supplied; a file whose
    // values did change (a master update, a standby's external writer) moves
    // them.
    #[tokio::test]
    async fn rereads_never_take_back_login_supplied_versions() {
        let (state, root) = temp_state(ServerRegion::Cn);
        state.load().await.unwrap();
        let file_before = std::fs::read(state.path()).unwrap();

        let applied = state
            .apply(VersionEvent::LoginSupplied(DataVersions {
                data_version: "d2".to_string(),
                asset_version: String::new(),
            }))
            .await
            .unwrap();
        assert!(!applied.file_changed && !applied.identity_changed);
        assert_eq!(sent(&state), some(["6.5.0", "h1", "d2", "a1"]));
        assert_eq!(
            state.current().data_version,
            "d1",
            "applied state is the file's"
        );
        assert_eq!(std::fs::read(state.path()).unwrap(), file_before);

        state.reread().await.unwrap();
        assert_eq!(sent(&state), some(["6.5.0", "h1", "d2", "a1"]));

        // The standby's external writer (or any other process) moves the
        // file on: a re-read follows it, app identity and data alike.
        std::fs::write(
            state.path(),
            r#"{"appVersion":"6.4.0","appHash":"h0","dataVersion":"d3","assetVersion":"a3"}"#,
        )
        .unwrap();
        let applied = state.reread().await.unwrap();
        assert!(applied.identity_changed);
        assert_eq!(sent(&state), some(["6.4.0", "h0", "d3", "a3"]));

        // A caller-read state goes through the same rule.
        state
            .apply(VersionEvent::LoginSupplied(DataVersions {
                data_version: "d4".to_string(),
                asset_version: "a4".to_string(),
            }))
            .await
            .unwrap();
        state
            .apply(VersionEvent::FileReread(on_disk(&state)))
            .await
            .unwrap();
        assert_eq!(sent(&state), some(["6.4.0", "h0", "d4", "a4"]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_push_is_authoritative_and_may_downgrade() {
        let (state, root) = temp_state(ServerRegion::Tw);
        state.load().await.unwrap();
        let mut headers = state.subscribe();
        headers.mark_unchanged();

        let applied = state
            .apply(VersionEvent::Pushed(identity("6.4.9", "pushed")))
            .await
            .unwrap();
        assert!(applied.file_changed && applied.identity_changed);
        assert!(headers.has_changed().unwrap(), "subscribers are notified");
        assert_eq!(sent(&state), some(["6.4.9", "pushed", "d1", "a1"]));
        let file = on_disk(&state);
        assert_eq!(
            (file.app_version.as_str(), file.app_hash.as_str()),
            ("6.4.9", "pushed")
        );
        assert_eq!((file.data_version.as_str(), file.cdn_version), ("d1", 5));

        // The same identity again: nothing written, nothing to notify.
        headers.mark_unchanged();
        let applied = state
            .apply(VersionEvent::Pushed(identity("6.4.9", "pushed")))
            .await
            .unwrap();
        assert!(!applied.file_changed && !applied.identity_changed);
        assert!(!headers.has_changed().unwrap());

        // A partial push keeps the other field.
        state
            .apply(VersionEvent::Pushed(identity("", "only-hash")))
            .await
            .unwrap();
        assert_eq!(sent(&state), some(["6.4.9", "only-hash", "d1", "a1"]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_push_never_creates_a_missing_file() {
        let root =
            std::env::temp_dir().join(format!("haruki_version_state_{}", uuid::Uuid::new_v4()));
        let path = root.join("version.json");
        let state = VersionState::new(ServerRegion::Jp, &path.to_string_lossy(), false);
        let error = state
            .apply(VersionEvent::Pushed(identity("6.5.0", "h")))
            .await
            .unwrap_err();
        assert!(matches!(error, VersionError::Persist(AppError::IoError(_))));
        assert!(!path.exists());
        assert!(state.reread().await.is_err());
        assert_eq!(state.headers(), IdentityHeaders::default());
    }

    // Only a push may move the app identity backwards: a peer's identity is
    // adopted forward only, a published master version keeps the on-disk
    // identity, and a login never touches it.
    #[tokio::test]
    async fn downgrades_come_only_from_a_push() {
        let (state, root) = temp_state(ServerRegion::Kr);
        state.load().await.unwrap();

        let adopt = |version: &str, hash: &str| VersionEvent::OwnerAdopt {
            identity: identity(version, hash),
            source: "owner",
        };
        let applied = state.apply(adopt("6.4.0", "older")).await.unwrap();
        assert!(!applied.file_changed && !applied.identity_changed);
        assert_eq!(on_disk(&state).app_version, "6.5.0");
        assert_eq!(sent(&state)[0].as_deref(), Some("6.5.0"));

        let applied = state.apply(adopt("6.6.0", "newer")).await.unwrap();
        assert!(applied.file_changed && applied.identity_changed);
        assert_eq!(sent(&state), some(["6.6.0", "newer", "d1", "a1"]));

        let applied = state
            .apply(VersionEvent::Published(VersionInfo {
                app_version: "6.0.0".to_string(),
                app_hash: "stale".to_string(),
                data_version: "d9".to_string(),
                asset_version: "a9".to_string(),
                asset_hash: String::new(),
                cdn_version: 9,
            }))
            .await
            .unwrap();
        assert!(applied.file_changed && !applied.identity_changed);
        assert_eq!(sent(&state), some(["6.6.0", "newer", "d9", "a9"]));
        assert!(Path::new(state.path()).with_file_name("d9.json").exists());

        state
            .apply(VersionEvent::LoginSupplied(DataVersions {
                data_version: "d10".to_string(),
                asset_version: "a10".to_string(),
            }))
            .await
            .unwrap();
        assert_eq!(sent(&state)[0].as_deref(), Some("6.6.0"));

        state
            .apply(VersionEvent::Pushed(identity("6.5.5", "fixed")))
            .await
            .unwrap();
        assert_eq!(sent(&state)[..2], some(["6.5.5", "fixed", "", ""])[..2]);
        assert_eq!(on_disk(&state).app_version, "6.5.5");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_patch_pin_applies_to_every_write_and_header() {
        let (state, root) = temp_state(ServerRegion::Cn);
        let state = VersionState::new(state.region(), state.path(), true);
        state.load().await.unwrap();
        assert_eq!(sent(&state)[0].as_deref(), Some("6.5.0"));
        state
            .apply(VersionEvent::Pushed(identity("6.6.2", "h")))
            .await
            .unwrap();
        assert_eq!(on_disk(&state).app_version, "6.6.0");
        assert_eq!(sent(&state)[0].as_deref(), Some("6.6.0"));
        // An unpinned value written by another process is sent pinned.
        std::fs::write(
            state.path(),
            r#"{"appVersion":"6.7.3","appHash":"h","dataVersion":"d","assetVersion":"a"}"#,
        )
        .unwrap();
        state.reread().await.unwrap();
        assert_eq!(state.current().app_version, "6.7.0");
        assert_eq!(sent(&state)[0].as_deref(), Some("6.7.0"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_state_belongs_to_one_client() {
        let state = VersionState::new(ServerRegion::Jp, "/unused", false);
        let gate = || Arc::new(EgressPool::single(ServerRegion::Jp, reqwest::Client::new()));
        assert!(state.attach_gate(gate()));
        assert!(!state.attach_gate(gate()));
    }

    #[test]
    fn identity_headers_iterate_in_wire_names() {
        let headers = IdentityHeaders {
            app_version: Some("6.5.0".to_string()),
            app_hash: None,
            data_version: Some("d".to_string()),
            asset_version: None,
        };
        assert_eq!(
            headers.iter().collect::<Vec<_>>(),
            [("X-App-Version", "6.5.0"), ("X-Data-Version", "d")]
        );
        assert_eq!(headers.get("X-Data-Version"), Some("d"));
        assert_eq!(headers.get("x-data-version"), None, "exact names only");
    }
}
