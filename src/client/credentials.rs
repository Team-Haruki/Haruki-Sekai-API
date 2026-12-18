//! Where a region's accounts come from: [`CredentialSource`].
//!
//! A region client gets its accounts from exactly one source, chosen from its
//! config ([`for_server`]):
//!
//! - [`LocalFiles`]: the account files in `servers.<region>.account_dir`.
//!   Loaded accounts log in at load; this node may push them to standbys.
//! - [`PushedSet`] (a standby, `account_sync.receive`): only the set the
//!   master pushed (`synced-accounts.json`, written by [`CredentialSource::import`]).
//!   It never logs in at load: the master is logged in with the same
//!   accounts, and a second login would displace its sessions.
//! - [`ProviderSource`] (`account_provider: external`): one account per
//!   configured key, read from the account provider and re-read every
//!   [`POLL_INTERVAL`]. Logs in on first use, under the api lock of the call.
//!
//! The source owns loading and reloading, the login credential (payload,
//! device id and [`LoginStyle`]), the per-call decoration and how a login
//! failure is judged ([`LoginFailure`]). The client owns the session pool,
//! the egress verdicts and the recoveries, and asks the source instead of
//! branching on the account kind.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::Value as JsonValue;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::{
    AccountProviderConfig, ExternalAccountProviderConfig, ServerConfig, ServerRegion,
};
use crate::error::AppError;

use super::account::{AccountType, SekaiAccount, SekaiAccountCP, SekaiAccountNuverse};
use super::account_provider::{AccountProvider, POLL_INTERVAL};
use super::session::AccountSession;
use super::token_utils;

/// The one account file a standby region loads: the set pushed by the master.
pub const SYNCED_ACCOUNTS_FILE: &str = "synced-accounts.json";

/// Which [`CredentialSource`] a region uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CredentialKind {
    Local,
    Pushed,
    Provider,
}

impl CredentialKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Pushed => "pushed",
            Self::Provider => "provider",
        }
    }
}

/// What a load found.
pub(crate) enum Load {
    /// The credentials were refreshed inside the existing sessions; the
    /// session set stays as it is (Provider).
    InPlace,
    /// The account set read from storage, in load order, with the number of
    /// account files seen (so "no file" and "no file parsed" differ).
    Accounts {
        accounts: Vec<AccountType>,
        files: usize,
    },
}

/// How a session that has to log in before a call does so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FirstUse {
    /// Before the call, under the login lock and then the api lock
    /// (`ensure_logged_in`); the call takes the api lock afterwards.
    LoginLock,
    /// Under the api lock the call then keeps (a Provider credential can be
    /// swapped by a poll, which takes the api lock: login and call see the
    /// same one). An unusable credential fails the call with
    /// `NoAccountError`; a session still without a token is a
    /// `SessionError`.
    UnderApiLock,
}

/// What a failed login says about its cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoginFailure {
    /// Judged like any login failure: it counts toward the route's login
    /// failure streak (`FailureKind::Login`).
    Route,
    /// The credential itself may be the cause (a Provider credential
    /// rejected with 403/500): it is re-read and retried once when it
    /// changed, counts as `FailureKind::ProviderLogin`, and a credential that
    /// stays rejected is deferred ([`CredentialSource::defer_login`]).
    Credential,
}

/// How a source learns about new credentials after the first load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Updates {
    /// Reload when the account directory changes (polling watcher).
    WatchDirectory,
    /// Re-read every session's credential at this interval
    /// ([`CredentialSource::refresh`]).
    Poll(Duration),
}

/// How a login authenticates, and so how the client sends it and reads its
/// answer. Chosen by the source, never inferred from the device id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoginStyle {
    /// Inside the account's session (file accounts): the session token is
    /// sent and the rotated one stored (`Exchange::Login`), the response is
    /// judged like any game response, and a Nuverse login adopts the user id
    /// the response registers.
    Session,
    /// With its credential alone (a Provider credential,
    /// `Exchange::CredentialLogin`): no session token is sent and none is
    /// rotated in; only a 200 is accepted (426 is `UpgradeRequired`, 503
    /// `UnderMaintenance`, anything else `InvalidHttpStatus`); the token is
    /// the body's `sessionToken` or the `x-session-token` header, and a
    /// login without one fails.
    Credential,
}

/// What a login sends: the login payload, the device id header that
/// replaces a configured `device_id` (a Provider credential), and how it
/// authenticates ([`LoginStyle`]). Holds credentials: never log it.
pub(crate) struct LoginCredential {
    pub(crate) payload: Vec<u8>,
    pub(crate) device_id: Option<String>,
    pub(crate) style: LoginStyle,
}

/// A region's accounts: see the module docs.
pub(crate) trait CredentialSource: Send + Sync {
    fn kind(&self) -> CredentialKind;

    /// Whether freshly loaded accounts log in during the load. `false` keeps
    /// them logged out until a call needs them.
    fn logs_in_at_load(&self) -> bool;

    /// The sessions the client starts with, before its first load.
    fn initial_sessions(&self) -> Vec<Arc<AccountSession>> {
        Vec::new()
    }

    /// Get the storage ready for the first load.
    fn prepare(&self) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async { Ok(()) })
    }

    /// Load the account set (a reload included). `sessions` is the current
    /// pool, for a source that refreshes credentials in place.
    fn load<'a>(
        &'a self,
        sessions: &'a [Arc<AccountSession>],
    ) -> BoxFuture<'a, Result<Load, AppError>>;

    /// The raw JSON objects of the account files, for pushing to standbys,
    /// with the number of `.json` files seen (`None`: no directory, or a
    /// source that has no files). Holds credentials: never log the result.
    fn export(&self) -> Result<(Vec<JsonValue>, Option<usize>), AppError>;

    /// Store an account set pushed by the master; returns whether it
    /// differed from what was stored. Refused unless this is a standby.
    fn import<'a>(
        &'a self,
        _accounts: &'a [JsonValue],
        _clear: bool,
    ) -> BoxFuture<'a, Result<bool, AppError>> {
        let region = self.region();
        Box::pin(async move {
            Err(AppError::Forbidden(format!(
                "{} does not accept pushed accounts on this node",
                region.as_str()
            )))
        })
    }

    fn region(&self) -> ServerRegion;

    fn updates(&self) -> Updates {
        Updates::WatchDirectory
    }

    /// Re-read `session`'s credential ([`Updates::Poll`]).
    fn refresh<'a>(&'a self, _session: &'a AccountSession) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn first_use(&self) -> FirstUse {
        FirstUse::LoginLock
    }

    /// Whether a Nuverse MySekai photo read goes through the recovery driver
    /// (relogin on 403, 426 recovery) like a game call. File accounts read a
    /// photo with one call, as they always have.
    fn recovers_photo_reads(&self) -> bool {
        false
    }

    /// What a login of `session` sends.
    fn login_credential(&self, session: &AccountSession) -> Result<LoginCredential, AppError>;

    /// Check that `session` may make a call on `epoch`'s route with `token`
    /// (its session token as the call will send it) and return the device
    /// id header the call carries instead of a configured one.
    fn decorate_call(
        &self,
        _session: &AccountSession,
        _epoch: u64,
        _token: Option<&str>,
    ) -> Result<Option<String>, AppError> {
        Ok(None)
    }

    fn classify_login_failure(&self, error: &AppError) -> LoginFailure;

    /// After a [`LoginFailure::Credential`] rejection: re-read the
    /// credential. `Some` is a different credential to log in with once
    /// more; `None` keeps the original error.
    fn reread_rejected<'a>(
        &'a self,
        _session: &'a AccountSession,
    ) -> BoxFuture<'a, Result<Option<LoginCredential>, AppError>> {
        Box::pin(async { Ok(None) })
    }

    /// Keep `session` out of rotation for a while after its credential was
    /// rejected again.
    fn defer_login(&self, _session: &AccountSession, _error: &AppError) {}
}

/// The source `config` selects for `region`. A region on an external
/// `account_provider` is never a standby (`ServerConfig::is_standby`).
pub(crate) fn for_server(
    region: ServerRegion,
    config: &ServerConfig,
) -> Result<Box<dyn CredentialSource>, AppError> {
    Ok(match &config.account_provider {
        AccountProviderConfig::External(provider) => {
            Box::new(ProviderSource::new(region, provider)?)
        }
        AccountProviderConfig::Local if config.is_standby() => {
            Box::new(PushedSet(AccountFiles::new(region, &config.account_dir)))
        }
        AccountProviderConfig::Local => {
            Box::new(LocalFiles(AccountFiles::new(region, &config.account_dir)))
        }
    })
}

/// A file account's login: its own payload, no device id override.
fn file_login_credential(session: &AccountSession) -> Result<LoginCredential, AppError> {
    Ok(LoginCredential {
        payload: session.dump_account()?,
        device_id: None,
        style: LoginStyle::Session,
    })
}

/// This node's own account files.
pub(crate) struct LocalFiles(pub(crate) AccountFiles);

impl CredentialSource for LocalFiles {
    fn kind(&self) -> CredentialKind {
        CredentialKind::Local
    }

    fn logs_in_at_load(&self) -> bool {
        true
    }

    fn load<'a>(
        &'a self,
        _sessions: &'a [Arc<AccountSession>],
    ) -> BoxFuture<'a, Result<Load, AppError>> {
        Box::pin(async move { self.0.load(None) })
    }

    fn export(&self) -> Result<(Vec<JsonValue>, Option<usize>), AppError> {
        self.0.export()
    }

    fn region(&self) -> ServerRegion {
        self.0.region
    }

    fn login_credential(&self, session: &AccountSession) -> Result<LoginCredential, AppError> {
        file_login_credential(session)
    }

    fn classify_login_failure(&self, _error: &AppError) -> LoginFailure {
        LoginFailure::Route
    }
}

/// A standby's copy of the master's accounts (`account_sync.receive`).
pub(crate) struct PushedSet(pub(crate) AccountFiles);

impl CredentialSource for PushedSet {
    fn kind(&self) -> CredentialKind {
        CredentialKind::Pushed
    }

    /// The master is logged in with these accounts, and a second login would
    /// displace its sessions: stay logged out until a call needs one.
    fn logs_in_at_load(&self) -> bool {
        false
    }

    fn prepare(&self) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async move {
            if !self.0.dir.as_os_str().is_empty() {
                // The directory may not exist before the first push, and the
                // account watcher only starts on an existing directory.
                tokio::fs::create_dir_all(&self.0.dir).await?;
            }
            Ok(())
        })
    }

    fn load<'a>(
        &'a self,
        _sessions: &'a [Arc<AccountSession>],
    ) -> BoxFuture<'a, Result<Load, AppError>> {
        Box::pin(async move { self.0.load(Some(SYNCED_ACCOUNTS_FILE)) })
    }

    fn export(&self) -> Result<(Vec<JsonValue>, Option<usize>), AppError> {
        self.0.export()
    }

    /// Stored as the region's only account file, owner-only and atomically.
    /// An empty set is refused unless `clear` says the master really has no
    /// accounts left; then the stored set is removed, so a standby cannot
    /// keep serving with accounts the operator took away.
    fn import<'a>(
        &'a self,
        accounts: &'a [JsonValue],
        clear: bool,
    ) -> BoxFuture<'a, Result<bool, AppError>> {
        Box::pin(self.store(accounts, clear))
    }

    fn region(&self) -> ServerRegion {
        self.0.region
    }

    fn login_credential(&self, session: &AccountSession) -> Result<LoginCredential, AppError> {
        file_login_credential(session)
    }

    fn classify_login_failure(&self, _error: &AppError) -> LoginFailure {
        LoginFailure::Route
    }
}

impl PushedSet {
    async fn store(&self, accounts: &[JsonValue], clear: bool) -> Result<bool, AppError> {
        let region = self.0.region;
        let dir = self.0.dir.as_path();
        let stored = dir.join(SYNCED_ACCOUNTS_FILE);
        if accounts.is_empty() {
            if !clear {
                return Err(AppError::ParseError(
                    "refusing an empty account set".to_string(),
                ));
            }
            return match tokio::fs::remove_file(&stored).await {
                Ok(()) => {
                    warn!(
                        "{} The master has no accounts left; removed the pushed set",
                        region.as_str().to_uppercase()
                    );
                    Ok(true)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.into()),
            };
        }
        for (index, account) in accounts.iter().enumerate() {
            // An object with no credential deserializes too (every field has
            // a default), so require the token the login is built from.
            let valid = account.is_object()
                && self
                    .0
                    .parse_value(account.clone(), Path::new("pushed"), Some(index))
                    .is_some_and(|parsed| !parsed.token().is_empty());
            if !valid {
                return Err(AppError::ParseError(format!(
                    "pushed account #{index} is not a {} account",
                    region.as_str()
                )));
            }
        }
        let bytes = serde_json::to_vec(accounts)
            .map_err(|e| AppError::ParseError(format!("account serialization: {}", e)))?;
        if tokio::fs::read(&stored)
            .await
            .is_ok_and(|current| current == bytes)
        {
            return Ok(false);
        }
        tokio::fs::create_dir_all(dir).await?;
        // Credentials: the file is created owner-only before any byte is
        // written, then renamed into place so a reload never sees half of it.
        let tmp = dir.join(format!(".{}.tmp", Uuid::new_v4()));
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp).await?;
        let written = async {
            use tokio::io::AsyncWriteExt;
            file.write_all(&bytes).await?;
            file.flush().await?;
            drop(file);
            tokio::fs::rename(&tmp, &stored).await
        }
        .await;
        if let Err(e) = written {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.into());
        }
        info!(
            "{} Stored {} account(s) pushed by the master",
            region.as_str().to_uppercase(),
            accounts.len()
        );
        Ok(true)
    }
}

/// Accounts served by the external account provider.
pub(crate) struct ProviderSource {
    region: ServerRegion,
    provider: AccountProvider,
    keys: Vec<String>,
}

impl ProviderSource {
    fn new(region: ServerRegion, config: &ExternalAccountProviderConfig) -> Result<Self, AppError> {
        Ok(Self::with_provider(
            AccountProvider::new(region, config)?,
            region,
            config.account_keys.clone(),
        ))
    }

    pub(super) fn with_provider(
        provider: AccountProvider,
        region: ServerRegion,
        keys: Vec<String>,
    ) -> Self {
        Self {
            region,
            provider,
            keys,
        }
    }

    fn tag(&self) -> String {
        self.region.as_str().to_uppercase()
    }
}

impl CredentialSource for ProviderSource {
    fn kind(&self) -> CredentialKind {
        CredentialKind::Provider
    }

    /// A Provider account logs in on first use.
    fn logs_in_at_load(&self) -> bool {
        false
    }

    fn initial_sessions(&self) -> Vec<Arc<AccountSession>> {
        self.keys
            .iter()
            .map(|key| Arc::new(AccountSession::from_provider(key.clone())))
            .collect()
    }

    /// Re-read every session's credential; the sessions stay.
    fn load<'a>(
        &'a self,
        sessions: &'a [Arc<AccountSession>],
    ) -> BoxFuture<'a, Result<Load, AppError>> {
        Box::pin(async move {
            futures::future::join_all(sessions.iter().map(|session| self.refresh(session))).await;
            Ok(Load::InPlace)
        })
    }

    fn export(&self) -> Result<(Vec<JsonValue>, Option<usize>), AppError> {
        Ok((Vec::new(), None))
    }

    fn region(&self) -> ServerRegion {
        self.region
    }

    fn updates(&self) -> Updates {
        Updates::Poll(POLL_INTERVAL)
    }

    fn refresh<'a>(&'a self, session: &'a AccountSession) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let Some(account) = session.provider() else {
                return;
            };
            let revision = account.state.lock().revision;
            let credential = match self.provider.fetch(&account.key).await {
                Ok(credential) => credential,
                Err(error) => {
                    warn!(region = %self.tag(), %error, "Provider account poll failed");
                    return;
                }
            };
            // The read runs outside the API lock so slow Provider reads do not
            // block game traffic. A recovery read may have won in the meantime.
            let _guard = crate::telemetry::timed_lock(
                self.region,
                crate::telemetry::AccountLock::Api,
                crate::telemetry::LockPurpose::Credential,
                session.lock_api(),
            )
            .await;
            let mut state = account.state.lock();
            if state.revision == revision && state.replace(credential) {
                session.invalidate();
            }
        })
    }

    fn first_use(&self) -> FirstUse {
        FirstUse::UnderApiLock
    }

    fn recovers_photo_reads(&self) -> bool {
        true
    }

    fn login_credential(&self, session: &AccountSession) -> Result<LoginCredential, AppError> {
        let account = session.provider().ok_or(AppError::NoAccountError)?;
        let credential = {
            let state = account.state.lock();
            state
                .credential()
                .filter(|_| state.usable(chrono::Utc::now().timestamp()))
                .cloned()
                .ok_or(AppError::NoAccountError)?
        };
        Ok(LoginCredential {
            payload: credential.account.dump()?,
            device_id: Some(credential.device_id.clone()),
            style: LoginStyle::Credential,
        })
    }

    /// The call needs the session's live token, and carries the credential's
    /// device id.
    fn decorate_call(
        &self,
        session: &AccountSession,
        epoch: u64,
        token: Option<&str>,
    ) -> Result<Option<String>, AppError> {
        if session.needs_login_on(epoch) || token.is_none() {
            return Err(AppError::SessionError);
        }
        let account = session.provider().ok_or(AppError::NoAccountError)?;
        let state = account.state.lock();
        let credential = state.credential().ok_or(AppError::NoAccountError)?;
        Ok(Some(credential.device_id.clone()))
    }

    /// A 403/500 may mean the credential was replaced at the provider.
    fn classify_login_failure(&self, error: &AppError) -> LoginFailure {
        if matches!(error, AppError::InvalidHttpStatus(403 | 500)) {
            LoginFailure::Credential
        } else {
            LoginFailure::Route
        }
    }

    /// Re-read the pinned account before retrying the original route. The
    /// old fingerprint may still be accepted through another game route, so
    /// only a different one is retried.
    fn reread_rejected<'a>(
        &'a self,
        session: &'a AccountSession,
    ) -> BoxFuture<'a, Result<Option<LoginCredential>, AppError>> {
        Box::pin(async move {
            let Some(account) = session.provider() else {
                return Ok(None);
            };
            let incoming = match self.provider.fetch(&account.key).await {
                Ok(credential) => credential,
                Err(error) => {
                    warn!(region = %self.tag(), %error, "Provider account recovery read failed");
                    return Ok(None);
                }
            };
            let replacement = {
                let mut state = account.state.lock();
                let previous = state
                    .credential()
                    .cloned()
                    .ok_or(AppError::NoAccountError)?;
                if state.replace(incoming) {
                    session.invalidate();
                }
                let current = state
                    .credential()
                    .cloned()
                    .ok_or(AppError::NoAccountError)?;
                if current.fingerprint == previous.fingerprint {
                    return Ok(None);
                }
                current
            };
            Ok(Some(LoginCredential {
                payload: replacement.account.dump()?,
                device_id: Some(replacement.device_id.clone()),
                style: LoginStyle::Credential,
            }))
        })
    }

    fn defer_login(&self, session: &AccountSession, error: &AppError) {
        if let Some(account) = session.provider() {
            account.state.lock().defer_login();
            session.invalidate();
            warn!(region = %self.tag(), %error, "Provider account login deferred");
        }
    }
}

/// The account files of a region's `account_dir`: parsing, export.
pub(crate) struct AccountFiles {
    region: ServerRegion,
    dir: PathBuf,
}

impl AccountFiles {
    pub(crate) fn new(region: ServerRegion, dir: &str) -> Self {
        Self {
            region,
            dir: PathBuf::from(dir),
        }
    }

    fn load(&self, only: Option<&str>) -> Result<Load, AppError> {
        info!(
            "{} Reloading accounts...",
            self.region.as_str().to_uppercase()
        );
        let (accounts, files) = self.parse(only)?;
        Ok(Load::Accounts { accounts, files })
    }

    /// Parse every account JSON file in the directory (only the file named
    /// `only` when set). Returns the parsed accounts and the number of
    /// `.json` files seen, so callers can distinguish "directory is empty"
    /// from "every file failed to parse".
    pub(crate) fn parse(&self, only: Option<&str>) -> Result<(Vec<AccountType>, usize), AppError> {
        let mut accounts = Vec::new();
        let mut json_file_count = 0usize;
        let account_dir = self.dir.as_path();
        if !account_dir.exists() {
            return Ok((accounts, json_file_count));
        }
        let entries = std::fs::read_dir(account_dir)
            .map_err(|e| AppError::ParseError(format!("Failed to read account dir: {}", e)))?;
        // Propagate entry errors instead of flattening them away: a transiently
        // unreadable directory must abort the reload, not read as "no accounts"
        // (which would clear the live session pool).
        for entry in entries {
            let entry = entry.map_err(|e| {
                AppError::ParseError(format!("Failed to read account entry: {}", e))
            })?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Some(only) = only {
                if path.file_name().and_then(|name| name.to_str()) != Some(only) {
                    // A standby serves the master's set only; a hand-copied
                    // file next to it would put the same account in the pool
                    // twice.
                    warn!(
                        "{} Ignoring {}: this region only loads the pushed account set",
                        self.region.as_str().to_uppercase(),
                        path.display()
                    );
                    continue;
                }
            }
            json_file_count += 1;
            let data = match std::fs::read(&path) {
                Ok(d) => d,
                Err(e) => {
                    warn!("Failed to read {}: {}", path.display(), e);
                    continue;
                }
            };
            match self.parse_file(&path, &data) {
                Ok(mut accs) => accounts.append(&mut accs),
                Err(e) => {
                    warn!("Failed to parse {}: {}", path.display(), e);
                }
            }
        }
        Ok((accounts, json_file_count))
    }

    fn parse_file(&self, path: &Path, data: &[u8]) -> Result<Vec<AccountType>, AppError> {
        let value: JsonValue = sonic_rs::from_slice(data)
            .map_err(|e| AppError::ParseError(format!("JSON parse error: {}", e)))?;
        let mut accounts = Vec::new();
        match value {
            JsonValue::Array(arr) => {
                for (idx, item) in arr.into_iter().enumerate() {
                    if let Some(acc) = self.parse_value(item, path, Some(idx)) {
                        accounts.push(acc);
                    }
                }
            }
            JsonValue::Object(_) => {
                if let Some(acc) = self.parse_value(value, path, None) {
                    accounts.push(acc);
                }
            }
            _ => {}
        }
        Ok(accounts)
    }

    fn parse_value(
        &self,
        value: JsonValue,
        path: &Path,
        idx: Option<usize>,
    ) -> Option<AccountType> {
        let log_prefix = if let Some(i) = idx {
            format!("[{}][{}]", path.display(), i)
        } else {
            format!("[{}]", path.display())
        };

        super::protocol::for_region(self.region).parse_account(value, &log_prefix)
    }

    /// The raw JSON objects of the account files, for pushing to standby
    /// nodes, with the number of `.json` files seen. Zero files in an
    /// existing directory is a confirmed empty set (the operator removed the
    /// accounts); files that yield no usable account are not.
    fn export(&self) -> Result<(Vec<JsonValue>, Option<usize>), AppError> {
        let account_dir = self.dir.as_path();
        let mut accounts = Vec::new();
        if !account_dir.exists() {
            return Ok((accounts, None));
        }
        let mut paths: Vec<_> = std::fs::read_dir(account_dir)?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        // A stable order keeps the pushed bytes identical between runs, which
        // is what lets the standby skip an unchanged set.
        paths.sort();
        let file_count = paths.len();
        for path in paths {
            let value: JsonValue = match sonic_rs::from_slice(&std::fs::read(&path)?) {
                Ok(value) => value,
                Err(e) => {
                    warn!("Skipping unparsable account file {}: {}", path.display(), e);
                    continue;
                }
            };
            let items = match value {
                JsonValue::Array(items) => items,
                JsonValue::Object(_) => vec![value],
                _ => continue,
            };
            // Push exactly what this node would load itself. The standby
            // refuses a set with one bad entry, so a stray object here must
            // not freeze every standby's copy.
            accounts.extend(items.into_iter().enumerate().filter_map(|(index, item)| {
                let usable = item.is_object()
                    && self
                        .parse_value(item.clone(), &path, Some(index))
                        .is_some_and(|parsed| !parsed.token().is_empty());
                usable.then_some(item)
            }));
        }
        Ok((accounts, Some(file_count)))
    }
}

pub(super) fn parse_cp_account(value: JsonValue, log_prefix: &str) -> Option<AccountType> {
    let json = serde_json::to_string(&value).ok()?;
    let mut account = match sonic_rs::from_str::<SekaiAccountCP>(&json) {
        Ok(account) => account,
        Err(e) => {
            warn!("{} CP unmarshal error: {}", log_prefix, e);
            return None;
        }
    };
    if let Ok(user_id) = token_utils::extract_user_id_from_jwt(&account.credential) {
        debug!("{} Extracted user_id from JWT: {}", log_prefix, user_id);
        account.user_id = user_id;
    } else if account.user_id.is_empty() {
        warn!(
            "{} Failed to extract user_id from JWT and no fallback",
            log_prefix
        );
    }
    Some(AccountType::CP(account))
}

pub(super) fn parse_nuverse_account(value: JsonValue, log_prefix: &str) -> Option<AccountType> {
    let json = serde_json::to_string(&value).ok()?;
    let mut account = match sonic_rs::from_str::<SekaiAccountNuverse>(&json) {
        Ok(account) => account,
        Err(e) => {
            warn!("{} Nuverse unmarshal error: {}", log_prefix, e);
            return None;
        }
    };
    if let Ok(user_id) = token_utils::extract_user_id_from_nuverse_token(&account.access_token) {
        debug!(
            "{} Extracted user_id from Nuverse token: {}",
            log_prefix, user_id
        );
        account.user_id = user_id;
    } else if account.user_id.is_empty() || account.user_id == "0" {
        warn!(
            "{} Failed to extract user_id from Nuverse token and no fallback",
            log_prefix
        );
    }
    Some(AccountType::Nuverse(account))
}
