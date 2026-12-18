//! What a version check found: which of master data, assets and the
//! version file need an update.

use tracing::{info, warn};

use super::MasterUpdater;
use crate::client::helper::{compare_version, effective_app_version, VersionInfo};
use crate::client::protocol::MasterSource;
use crate::client::LoginResponse;
use sekai_core::version::AppIdentity;

impl MasterUpdater {
    /// `(master, asset, version save)` updates `login` calls for against the
    /// version file's `current` state.
    pub(super) fn required_updates(
        &self,
        login: &LoginResponse,
        current: &VersionInfo,
    ) -> (bool, bool, bool) {
        match self.ctx.protocol().master_source() {
            MasterSource::ApiSplits => {
                let (master, asset) = self.check_cp_versions(login, current);
                (master, asset, master || asset)
            }
            MasterSource::Cdn => {
                if login.data_version.trim().is_empty()
                    || login.asset_version.trim().is_empty()
                    || login.cdn_version <= 0
                {
                    warn!(
                        "{} Ignoring incomplete Nuverse version metadata: dataVersion_present={}, assetVersion_present={}, cdnVersion={}",
                        self.region.as_str().to_uppercase(),
                        !login.data_version.trim().is_empty(),
                        !login.asset_version.trim().is_empty(),
                        login.cdn_version
                    );
                }
                check_nuverse_versions(login, current)
            }
        }
    }

    pub(super) fn log_master_update(&self, login: &LoginResponse, is_new_version: bool) {
        if !is_new_version {
            return;
        }
        let region = self.region.as_str().to_uppercase();
        match self.ctx.protocol().master_source() {
            MasterSource::ApiSplits => {
                info!("{} New master data version: {}", region, login.data_version)
            }
            MasterSource::Cdn => info!(
                "{} New master data version (cdnVersion: {})",
                region, login.cdn_version
            ),
        }
    }

    fn check_cp_versions(&self, login: &LoginResponse, current: &VersionInfo) -> (bool, bool) {
        // A version string that fails to parse must not silently freeze updates
        // forever: log it, and treat "different and unparseable" as an update.
        let compare_or_differ = |what: &str, new: &str, cur: &str| -> bool {
            if new.trim().is_empty() {
                warn!(
                    "{} Ignoring empty {} version from login",
                    self.region.as_str().to_uppercase(),
                    what
                );
                return false;
            }
            match compare_version(new, cur) {
                Ok(newer) => newer,
                Err(e) => {
                    warn!(
                        "{} Failed to compare {} versions ({:?} vs {:?}): {}; \
treating difference as an update",
                        self.region.as_str().to_uppercase(),
                        what,
                        new,
                        cur,
                        e
                    );
                    new != cur
                }
            }
        };
        let need_master = compare_or_differ("data", &login.data_version, &current.data_version);
        let need_asset = compare_or_differ("asset", &login.asset_version, &current.asset_version);

        (need_master, need_asset)
    }

    /// The appVersion the current check logged in with: the account node's
    /// (as this node will store it) for a remote login, else the one the
    /// local client sent. Empty when unknown.
    pub(super) fn login_app_version(&self, remote_app: Option<&AppIdentity>) -> String {
        match remote_app {
            Some(app) if !app.app_version.trim().is_empty() => effective_app_version(
                self.ctx.config().pin_app_version_patch_to_zero,
                app.app_version.trim(),
            ),
            Some(_) => String::new(),
            None => self.ctx.version_state().current().app_version,
        }
    }
}

pub(super) fn check_nuverse_versions(
    login: &LoginResponse,
    current: &VersionInfo,
) -> (bool, bool, bool) {
    let need_cdn_update = login.cdn_version > current.cdn_version;
    let need_asset_update = need_cdn_update && !login.asset_version.trim().is_empty();
    let need_data_version_save =
        !login.data_version.trim().is_empty() && login.data_version != current.data_version;
    let need_version_save = need_cdn_update || need_data_version_save;
    (need_cdn_update, need_asset_update, need_version_save)
}

/// The identity of the dump a login's version produces, for the prune
/// stage's two-dump rule (a re-dump of the same version is not a second
/// dump), as `<dataVersion>/<cdnVersion>`. A CDN master (Nuverse) is one
/// package per cdnVersion, whatever the dataVersion, so its data part is
/// left empty: a dataVersion that moved on alone does not make the same
/// package a second dump. `None` when the login reported nothing that
/// identifies the payload, which keeps the rule as it was (every dump
/// counts).
pub(super) fn dump_version(source: MasterSource, login: &LoginResponse) -> Option<String> {
    let data_version = match source {
        MasterSource::ApiSplits => login.data_version.trim(),
        MasterSource::Cdn => "",
    };
    (!data_version.is_empty() || login.cdn_version > 0)
        .then(|| format!("{}/{}", data_version, login.cdn_version))
}
