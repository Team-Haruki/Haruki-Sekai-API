//! The headers a call is sent with: the version identity (owned by the
//! region's `VersionState`) and the JP cookie.

use crate::client::session::AccountSession;
use crate::client::version_state::{DataVersions, IdentityHeaders};
use crate::error::AppError;
use sekai_core::version::VersionInfo;

use super::calls::Sent;
use super::{LoginResponse, SekaiClient};

impl SekaiClient {
    /// The version-file state last applied (what the client logs in with,
    /// apart from login-supplied data/asset versions).
    pub fn version(&self) -> VersionInfo {
        self.version_state().current()
    }

    /// The identity headers as they are sent now.
    pub fn identity_headers(&self) -> IdentityHeaders {
        self.version_state().headers()
    }

    /// A request header as the next game call sends it: an identity header
    /// from the version state, anything else from the configured headers
    /// and the JP cookie.
    pub fn wire_header(&self, name: &str) -> Option<String> {
        let identity = self
            .version_state()
            .with_headers(|headers| headers.get(name).map(str::to_string));
        identity.or_else(|| self.headers.lock().get(name).cloned())
    }

    pub(super) fn data_version_header(&self) -> Option<String> {
        self.version_state().data_version_header()
    }

    /// Snapshot what the next call on `session` will be sent with.
    pub(super) fn sent(&self, session: &AccountSession) -> Sent {
        Sent {
            token: session.get_session_token(),
            data_version: self.data_version_header(),
        }
    }

    /// Login metadata only ever moves the data/asset version headers
    /// (`VersionEvent::LoginSupplied`). The app identity (`X-App-Version`,
    /// `X-App-Hash`) comes solely from the version file, which only the
    /// app-identity push and the registry write: an appVersion reported by a
    /// game server is never adopted.
    pub(super) fn update_version_headers_from_login(&self, login: &LoginResponse) {
        self.version_state().apply_login_supplied(&DataVersions {
            data_version: login.data_version.clone(),
            asset_version: login.asset_version.clone(),
        });
    }

    /// Re-read the version file and apply it (`VersionEvent::FileReread`):
    /// the app identity follows the file, the data/asset headers only when
    /// the file's values changed since they were last applied.
    pub async fn refresh_version(&self) -> Result<(), AppError> {
        self.version_state().reread().await.map(|_| ())
    }

    pub async fn refresh_cookies(&self) -> Result<(), AppError> {
        if let Some(ref helper) = self.cookie_helper {
            let cookie = helper.get_cookies(self.proxy.as_deref()).await?;
            self.headers.lock().insert("Cookie".to_string(), cookie);
        }
        Ok(())
    }
}
