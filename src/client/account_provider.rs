use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use tracing::warn;

use crate::config::{ExternalAccountProviderConfig, ServerRegion};
use crate::error::AppError;

use super::account::SekaiAccountNuverse;
use super::token_utils::provider_login_claims;

pub(super) const POLL_INTERVAL: Duration = Duration::from_secs(60);

pub(super) struct AccountProvider {
    http: Client,
    endpoint: Url,
    authorization: HeaderValue,
    region: ServerRegion,
    group: String,
}

/// The provider's project token: from the environment variable `token_env`
/// names (as before `token_file` existed), else from `token_file`.
fn project_token(
    region: ServerRegion,
    config: &ExternalAccountProviderConfig,
) -> Result<String, AppError> {
    let region = region.as_str().to_uppercase();
    match (
        config.token_env.is_empty(),
        config.token_file.trim().is_empty(),
    ) {
        (false, false) => Err(AppError::Internal(format!(
            "{region} Provider project token: set only one of token_env and token_file"
        ))),
        (false, true) => std::env::var(&config.token_env).map_err(|_| {
            AppError::Internal(format!(
                "{region} Provider project token environment variable {} is unavailable",
                config.token_env
            ))
        }),
        (true, false) => {
            let path = config.token_file.trim();
            let token = std::fs::read_to_string(path).map_err(|e| {
                AppError::Internal(format!(
                    "{region} Provider project token file {path} is unreadable: {e}"
                ))
            })?;
            let token = token.trim_end_matches(['\n', '\r']);
            if token.is_empty() {
                return Err(AppError::Internal(format!(
                    "{region} Provider project token file {path} is empty"
                )));
            }
            Ok(token.to_string())
        }
        (true, true) => Err(AppError::Internal(format!(
            "{region} Provider project token: set token_env or token_file"
        ))),
    }
}

impl AccountProvider {
    pub(super) fn new(
        region: ServerRegion,
        config: &ExternalAccountProviderConfig,
    ) -> Result<Self, AppError> {
        let token = project_token(region, config)?;
        Self::with_token(region, config, &token)
    }

    pub(super) fn with_token(
        region: ServerRegion,
        config: &ExternalAccountProviderConfig,
        token: &str,
    ) -> Result<Self, AppError> {
        if !super::protocol::for_region(region).supports_account_provider() {
            return Err(AppError::InvalidServerRegion(region.as_str().to_string()));
        }
        let keys: HashSet<_> = config.account_keys.iter().collect();
        if config.group.trim().is_empty()
            || keys.is_empty()
            || keys.len() != config.account_keys.len()
            || keys.iter().any(|key| key.trim().is_empty())
        {
            return Err(AppError::Internal(
                "Provider requires a group and distinct nonempty account keys".into(),
            ));
        }
        let mut endpoint = Url::parse(&config.base_url)
            .map_err(|_| AppError::Internal("Invalid Provider base URL".into()))?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(AppError::Internal("Invalid Provider base URL".into()));
        }
        endpoint
            .path_segments_mut()
            .map_err(|_| AppError::Internal("Invalid Provider base URL path".into()))?
            .pop_if_empty()
            .extend(["v1", "account"]);
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", token.trim()))
            .ok()
            .filter(|_| !token.trim().is_empty())
            .ok_or_else(|| AppError::Internal("Invalid Provider project token".into()))?;
        authorization.set_sensitive(true);
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            http,
            endpoint,
            authorization,
            region,
            group: config.group.clone(),
        })
    }

    pub(super) async fn fetch(
        &self,
        key: &str,
    ) -> Result<Option<Arc<ProviderCredential>>, AppError> {
        let response = self
            .http
            .get(self.endpoint.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .query(&[
                ("region", self.region.as_str()),
                ("group", &self.group),
                ("key", key),
            ])
            .send()
            .await
            .map_err(|_| AppError::NetworkError("Provider account read failed".into()))?;
        match response.status() {
            StatusCode::NOT_FOUND => return Ok(None),
            StatusCode::CONFLICT => {
                warn!(region = %self.region.as_str().to_uppercase(), "Provider account needs reauthentication");
                return Ok(None);
            }
            StatusCode::OK => {}
            status => return Err(AppError::InvalidHttpStatus(status.as_u16())),
        }
        let view: AccountView = response
            .json()
            .await
            .map_err(|_| AppError::UpstreamData("Invalid Provider account response".into()))?;
        if view.region != self.region || view.group_name != self.group || view.account_key != key {
            return Err(AppError::UpstreamData(
                "Provider returned an unexpected account".into(),
            ));
        }
        if !view.available
            || view.access_token_invalid
            || view.access_token_exp <= chrono::Utc::now().timestamp()
        {
            return Ok(None);
        }
        if view.access_token_sha256.len() != 64
            || !view
                .access_token_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(AppError::UpstreamData(
                "Unusable Provider account response".into(),
            ));
        }
        let (user_id, device_id) = provider_login_claims(&view.access_token)
            .map_err(|_| AppError::UpstreamData("Invalid Provider login claims".into()))?;
        Ok(Some(Arc::new(ProviderCredential {
            account: SekaiAccountNuverse {
                user_id,
                device_id: String::new(),
                access_token: view.access_token,
            },
            device_id,
            fingerprint: view.access_token_sha256.to_ascii_lowercase(),
            expires_at: view.access_token_exp,
            last_modified: view.last_modified,
        })))
    }
}

#[derive(Deserialize)]
struct AccountView {
    region: ServerRegion,
    group_name: String,
    account_key: String,
    available: bool,
    access_token: String,
    access_token_sha256: String,
    access_token_invalid: bool,
    access_token_exp: i64,
    last_modified: i64,
}

pub(super) struct ProviderCredential {
    pub(super) account: SekaiAccountNuverse,
    pub(super) device_id: String,
    pub(super) fingerprint: String,
    expires_at: i64,
    last_modified: i64,
}

pub(super) struct ProviderAccount {
    pub(super) key: String,
    pub(super) state: Mutex<ProviderAccountState>,
}

#[derive(Default)]
pub(super) struct ProviderAccountState {
    pub(super) revision: u64,
    credential: Option<Arc<ProviderCredential>>,
    retry_after: Option<Instant>,
}

impl ProviderAccountState {
    pub(super) fn credential(&self) -> Option<&Arc<ProviderCredential>> {
        self.credential.as_ref()
    }

    pub(super) fn usable(&self, now: i64) -> bool {
        self.retry_after
            .is_none_or(|deadline| Instant::now() >= deadline)
            && self
                .credential()
                .is_some_and(|credential| credential.expires_at > now)
    }

    /// Apply a keyed read while holding the session's API lock. Returns whether
    /// the existing rolling game session must be discarded.
    pub(super) fn replace(&mut self, credential: Option<Arc<ProviderCredential>>) -> bool {
        let current = self.credential.as_ref();
        if let (Some(current), Some(next)) = (current, credential.as_ref()) {
            if next.last_modified < current.last_modified
                || (next.last_modified == current.last_modified
                    && next.fingerprint == current.fingerprint
                    && next.expires_at == current.expires_at)
            {
                return false;
            }
        }
        self.revision += 1;
        if current.map(|c| &c.fingerprint) != credential.as_ref().map(|c| &c.fingerprint) {
            self.retry_after = None;
        }
        let reset_session = current.map(|c| (&c.account.user_id, &c.device_id))
            != credential
                .as_ref()
                .map(|c| (&c.account.user_id, &c.device_id));
        self.credential = credential;
        reset_session
    }

    pub(super) fn defer_login(&mut self) {
        self.retry_after = Some(Instant::now() + POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(token_env: &str, token_file: &str) -> ExternalAccountProviderConfig {
        ExternalAccountProviderConfig {
            base_url: "http://provider.example".into(),
            group: "sekai-api".into(),
            token_env: token_env.into(),
            token_file: token_file.into(),
            account_keys: vec!["key".into()],
            unknown_keys: Vec::new(),
        }
    }

    #[test]
    fn the_project_token_comes_from_token_env_or_token_file() {
        let region = ServerRegion::Cn;
        let dir =
            std::env::temp_dir().join(format!("haruki_provider_token_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("token");
        std::fs::write(&file, "file-token\n").unwrap();
        let file = file.to_str().unwrap();
        assert_eq!(
            project_token(region, &provider("", file)).unwrap(),
            "file-token"
        );

        let empty = dir.join("empty");
        std::fs::write(&empty, "\r\n").unwrap();
        let error = project_token(region, &provider("", empty.to_str().unwrap()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("is empty"), "{error}");
        let error = project_token(region, &provider("", "/nonexistent/token"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("is unreadable"), "{error}");
        let error = project_token(region, &provider("HARUKI_TEST_UNSET_PROVIDER_TOKEN", file))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("set only one of token_env and token_file"),
            "{error}"
        );
        let error = project_token(region, &provider("", ""))
            .unwrap_err()
            .to_string();
        assert!(error.contains("set token_env or token_file"), "{error}");
        // token_env alone keeps its old behaviour.
        let error = project_token(region, &provider("HARUKI_TEST_UNSET_PROVIDER_TOKEN", ""))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("environment variable HARUKI_TEST_UNSET_PROVIDER_TOKEN is unavailable"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
