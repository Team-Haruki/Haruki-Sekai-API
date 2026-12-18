//! Logins: the serving login (with standby probes and the login gate), the
//! version-check login (`probe_login`), and the Nuverse login metadata.

use std::collections::HashMap;
use std::time::Duration;

use bytes::Bytes;
use tracing::{debug, info, warn};

use crate::client::credentials::{LoginCredential, LoginFailure, LoginStyle};
use crate::client::egress::{EgressRoute, FailureKind};
use crate::client::protocol::LoginRequest;
use crate::client::session::{AccountSession, ApiGuard};
use crate::client::transport::{Exchange, GameRequest, SendFailure};
use crate::error::AppError;
use crate::telemetry::{self, AccountLock, LockPurpose, LoginPurpose, ReloginTrigger};

use super::{LoginResponse, SekaiClient};

/// What a serving login is for, which decides whether the region's login
/// budget (`client::login_budget`) rations it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoginCause {
    /// An account load (startup, an account-set change, [`SekaiClient::login`]):
    /// bounded by the account set, never refused by the budget.
    Load,
    /// A relogin: a recovery, a login before a session's first use (after an
    /// egress switch, a standby's first call, a Provider account). Rationed.
    Relogin,
}

/// The `kind` label of a relogin the budget refused.
const THROTTLED_RELOGIN: &str = "relogin";

/// The status table of a login by credential ([`LoginStyle::Credential`], a
/// Provider account), checked before the body is read; the one exception
/// to `recovery::classify_status` (docs/failover.md, "Provider logins").
/// Only a 200 is a login (its body is then read as any login's); 426 and
/// 503 keep their meaning; every other status, whatever its content type,
/// is `InvalidHttpStatus` with that status, which the source classifies
/// (`classify_login_failure`: 403/500 may be a replaced credential).
pub(super) fn credential_login_status(status: u16) -> Result<(), AppError> {
    match status {
        200 => Ok(()),
        426 => Err(AppError::UpgradeRequired),
        503 => Err(AppError::UnderMaintenance),
        status => Err(AppError::InvalidHttpStatus(status)),
    }
}

impl SekaiClient {
    /// Log `session` in through the active egress route (an account load:
    /// the login budget does not ration it).
    ///
    /// Fails fast while the login gate is closed. A failure that indicts the
    /// route (see `client::egress`) is settled here: the same account logs in
    /// through standby routes, and the region moves to the first one that
    /// accepts it; if none does, the gate closes.
    pub async fn login(&self, session: &AccountSession) -> Result<LoginResponse, AppError> {
        let api = telemetry::timed_lock(
            self.region,
            AccountLock::Api,
            LockPurpose::Load,
            session.lock_api(),
        )
        .await;
        self.login_locked(&api, LoginCause::Load).await
    }

    /// Take one login from the region's budget; `false` (counted as
    /// throttled under `kind`) when it is spent.
    fn take_login_budget(&self, kind: &'static str) -> bool {
        if self.login_budget.try_take(self.session_count()) {
            return true;
        }
        telemetry::login_throttled(self.region, kind);
        false
    }

    /// A serving login of the account whose api lock `api` holds (see
    /// [`Self::login`]). Private: outside the client, log in with
    /// [`Self::login`] (serving) or [`Self::probe_login`] (version check).
    ///
    /// A [`LoginCause::Relogin`] is rationed by the login budget after the
    /// gate: over budget it fails at once with `SessionError` (as a relogin
    /// behind a closed gate does), sends nothing and judges nothing (no
    /// failure streak, no standby probe, no gate). Recoveries report it as
    /// the class of the rejection they recovered from (`relogin_failure`).
    pub(super) async fn login_locked(
        &self,
        api: &ApiGuard<'_>,
        cause: LoginCause,
    ) -> Result<LoginResponse, AppError> {
        let session = api.session();
        if let Err(gated) = self.egress.check_gate() {
            telemetry::login_gate_rejection(self.region);
            return Err(gated);
        }
        if cause == LoginCause::Relogin && !self.take_login_budget(THROTTLED_RELOGIN) {
            return Err(AppError::SessionError);
        }
        let (epoch, route) = self.egress.active_route();
        let purpose = LoginPurpose::Serving;
        let mut result = self.login_rereading_credential(api, route, purpose).await;
        if matches!(result, Err(AppError::CookieExpired)) && self.recover_cookies().await.is_ok() {
            result = self.login_via(api, route, None, purpose).await;
        }
        let error = match result {
            Ok(login) => {
                // Stamped with the route the login used. If the region
                // switched while it was in flight, the stamp is already
                // stale and the session logs in again before its next call.
                session.mark_logged_in(epoch);
                self.egress.note_login_success(epoch);
                return Ok(login);
            }
            // Maintenance and cookie expiry are not the route's doing.
            Err(e @ (AppError::UnderMaintenance | AppError::CookieExpired)) => return Err(e),
            Err(e @ AppError::NoAccountError) => return Err(e),
            Err(e) => e,
        };
        let credential_rejected =
            self.credentials.classify_login_failure(&error) == LoginFailure::Credential;
        if credential_rejected && self.egress.len() == 1 {
            self.credentials.defer_login(session, &error);
            return Err(error);
        }
        let failure = if credential_rejected {
            FailureKind::ProviderLogin
        } else {
            FailureKind::Login
        };
        let Some(evaluation) =
            self.egress
                .note_failure(epoch, failure, session.key(), &error, self.session_count())
        else {
            if credential_rejected && epoch == self.egress.epoch() {
                self.credentials.defer_login(session, &error);
            }
            return Err(error);
        };
        match self.probe_standbys(api, evaluation, &error).await {
            Ok(login) => Ok(login),
            Err(evaluation) => {
                if credential_rejected {
                    evaluation.rest();
                    if epoch == self.egress.epoch() {
                        self.credentials.defer_login(session, &error);
                    }
                } else if matches!(error, AppError::NetworkError(_)) {
                    // The login never reached the game, so there is no
                    // verdict to act on and no login load to shed. Closing
                    // the gate would only keep the region down after the
                    // network is back.
                    evaluation.rest();
                } else {
                    evaluation.reject(&error);
                }
                Err(error)
            }
        }
    }

    /// One version-check login attempt of the account whose api lock `api`
    /// holds (see [`Self::probe_login`]).
    ///
    /// It logs in like [`Self::login_locked`] (same route, cookie and
    /// provider recovery) but stays out of the serving route's verdicts: a
    /// failure is not counted toward the egress failure streak, probes no
    /// standby and never closes the login gate; nothing here counts toward
    /// futility. The login gate applies as it does to any login: closed, it
    /// fails the check fast; once its backoff has run out the check may be
    /// the half-open probe, which re-arms the gate with a doubled backoff, so
    /// a route that keeps rejecting sees at most one login per backoff (up to
    /// 5 min) from version checks, however quiet serving traffic is. The
    /// login budget does not ration it and it takes no token: its own
    /// schedule (one check a minute per region) already bounds it, and
    /// serving relogins that spend every token as it refills must not starve
    /// the producer's check. A success is reported like any login: it proves logins work on the
    /// route, and a login-caused gate reopens (a futility gate does not). A
    /// Provider account the game rejects ambiguously (403/500) after its
    /// credential re-read is deferred like on a serving login. The outcome
    /// is logged and counted in `haruki_sekai_version_probe_logins_total`.
    pub(super) async fn probe_login_locked(
        &self,
        api: &ApiGuard<'_>,
    ) -> Result<LoginResponse, AppError> {
        self.probe_gate()?;
        self.probe_login_through_gate(api).await
    }

    /// The login gate's verdict on a version-check login: a closed gate
    /// refuses it (counted as `gated`) with the error it closed on; once its
    /// backoff has run out, letting the check through re-arms it.
    fn probe_gate(&self) -> Result<(), AppError> {
        self.egress.check_gate().inspect_err(|_| {
            telemetry::version_probe_login(self.region, "gated");
        })
    }

    /// [`Self::probe_login_locked`] after the gate let it through: the
    /// login is sent.
    async fn probe_login_through_gate(
        &self,
        api: &ApiGuard<'_>,
    ) -> Result<LoginResponse, AppError> {
        let session = api.session();
        let (epoch, route) = self.egress.active_route();
        let purpose = LoginPurpose::VersionCheck;
        let mut result = self.login_rereading_credential(api, route, purpose).await;
        if matches!(result, Err(AppError::CookieExpired)) && self.recover_cookies().await.is_ok() {
            result = self.login_via(api, route, None, purpose).await;
        }
        match &result {
            Ok(_) => {
                session.mark_logged_in(epoch);
                self.egress.note_login_success(epoch);
                telemetry::version_probe_login(self.region, "ok");
            }
            // The game is down for maintenance: not a failure of anything
            // here. The producer logs the maintenance once, not each check.
            Err(AppError::UnderMaintenance) => {
                debug!(
                    "{} Version-check login: the game is under maintenance",
                    self.region.as_str().to_uppercase()
                );
                telemetry::version_probe_login(self.region, "maintenance");
            }
            Err(error) => {
                warn!(
                    "{} Version-check login failed (not counted against the egress route): {}",
                    self.region.as_str().to_uppercase(),
                    error
                );
                telemetry::version_probe_login(self.region, "failed");
                // The credential was re-read and is still rejected: keep the
                // account out of rotation for a poll interval, as a serving
                // login would, instead of letting the next caller resend it.
                if self.credentials.classify_login_failure(error) == LoginFailure::Credential
                    && epoch == self.egress.epoch()
                {
                    self.credentials.defer_login(session, error);
                }
            }
        }
        result
    }

    /// The version check: log `session` in without letting the outcome judge
    /// the serving egress route, and return the version metadata the game
    /// reports. The one entry point for the producer's every-minute check
    /// and `/internal/login-probe`; never build this from [`Self::login`].
    ///
    /// The account's api lock is held for the whole check (logins and the
    /// metadata read rotate its one-time token, so racing a serving call on
    /// the same account would spoil that call's token). Each login is a
    /// version-check login (see `probe_login_locked`): a failure is
    /// counted in `haruki_sekai_version_probe_logins_total` but never enters
    /// the failure streak, probes no standby and never closes the login gate.
    ///
    /// A login refused with 426 recovers like a game call's 426 does, minus
    /// what would let a probe judge the route: the version file is re-read,
    /// the account logs in once more, and a successful relogin's data/asset
    /// versions are adopted into the headers (`adopt_login_versions`), so the
    /// serving calls that follow do not each run into the same 426. Nothing
    /// here counts toward futility (a probe makes no game call that a relogin
    /// could fail to cure), and a relogin refused with 426 again fails the
    /// check at once instead of waiting for an app update: the next check
    /// comes within a minute.
    ///
    /// A gate that refuses the check fails it at once, whatever error the gate
    /// closed on: no login was sent, so a gate closed on a 426 is not a 426
    /// to recover from (the version file is not re-read).
    pub async fn probe_login(&self, session: &AccountSession) -> Result<LoginResponse, AppError> {
        let api = telemetry::timed_lock(
            self.region,
            AccountLock::Api,
            LockPurpose::VersionCheck,
            session.lock_api(),
        )
        .await;
        self.probe_gate()?;
        let login = match self.probe_login_through_gate(&api).await {
            Err(AppError::UpgradeRequired) => {
                warn!(
                    "{} Server upgrade required during the version-check login, refreshing version...",
                    self.region.as_str().to_uppercase()
                );
                self.refresh_version().await?;
                let login = self.probe_login_locked(&api).await?;
                if self.login_carries_versions(&login) {
                    self.update_version_headers_from_login(&login);
                }
                // An incomplete Nuverse login: the metadata read below moves
                // the headers.
                login
            }
            result => result?,
        };
        self.resolve_login_version_metadata(&api, login).await
    }

    /// One login attempt through `route`, with no gate and no failover,
    /// counted under `purpose`.
    pub(super) async fn login_via(
        &self,
        api: &ApiGuard<'_>,
        route: &EgressRoute,
        timeout: Option<Duration>,
        purpose: LoginPurpose,
    ) -> Result<LoginResponse, AppError> {
        let credential = self.credentials.login_credential(api.session())?;
        self.send_login(api, route, timeout, &credential, purpose)
            .await
    }

    /// A login through `route` that, when the source says the credential
    /// may be the cause of a rejection ([`LoginFailure::Credential`]),
    /// re-reads it and logs in once more with a different one.
    pub(super) async fn login_rereading_credential(
        &self,
        api: &ApiGuard<'_>,
        route: &EgressRoute,
        purpose: LoginPurpose,
    ) -> Result<LoginResponse, AppError> {
        let error = match self.login_via(api, route, None, purpose).await {
            Err(error)
                if self.credentials.classify_login_failure(&error) == LoginFailure::Credential =>
            {
                error
            }
            result => return result,
        };
        match self.credentials.reread_rejected(api.session()).await? {
            Some(replacement) => {
                telemetry::relogin(self.region, ReloginTrigger::Provider);
                self.send_login(api, route, None, &replacement, purpose)
                    .await
            }
            None => Err(error),
        }
    }

    /// One login request to the game (every route, probes included): the
    /// login rate an egress IP shows, counted under `purpose`.
    pub(super) async fn send_login(
        &self,
        api: &ApiGuard<'_>,
        route: &EgressRoute,
        timeout: Option<Duration>,
        credential: &LoginCredential,
        purpose: LoginPurpose,
    ) -> Result<LoginResponse, AppError> {
        telemetry::login_attempt(self.region, purpose);
        let result = self
            .send_login_request(api, route, timeout, credential)
            .await;
        telemetry::login_result(self.region, purpose, &result.as_ref().map(|_| ()));
        result
    }

    /// The login request itself, through the transport on `route`, sent
    /// and read as the credential's [`LoginStyle`] says.
    pub(super) async fn send_login_request(
        &self,
        api: &ApiGuard<'_>,
        route: &EgressRoute,
        timeout: Option<Duration>,
        credential: &LoginCredential,
    ) -> Result<LoginResponse, AppError> {
        let session = api.session();
        let device_id = credential.device_id.as_deref();
        let by_credential = credential.style == LoginStyle::Credential;
        let encrypted = Bytes::from(self.cryptor().pack_bytes(&credential.payload)?);
        let transport = self.transport();
        let LoginRequest { method, path } = self.protocol().login_request(&session.user_id());
        let url = transport.url(&path);
        let token = session.get_session_token();
        info!("Account #{} logging in...", session.user_id());
        let request = GameRequest {
            exchange: if by_credential {
                Exchange::CredentialLogin
            } else {
                Exchange::Login
            },
            method,
            url,
            device_id,
            token: token.as_deref(),
            query: None,
            body: Some(encrypted),
            timeout,
            header_timeout: None,
        };
        let resp = transport
            .send(route, None, session, request)
            .await
            .map_err(SendFailure::into_app_error)?;
        let credential_session_token = if by_credential {
            credential_login_status(resp.status().as_u16())?;
            resp.headers()
                .get("x-session-token")
                .and_then(|value| value.to_str().ok())
                .filter(|token| !token.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        let login_resp: LoginResponse = self.handle_response(resp).await?;
        if !login_resp.session_token.is_empty() {
            session.set_session_token(Some(login_resp.session_token.clone()));
        } else if let Some(token) = credential_session_token {
            session.set_session_token(Some(token));
        } else if by_credential {
            return Err(AppError::UpstreamData(
                "Missing Provider-backed game session token".into(),
            ));
        }
        if !by_credential {
            if let Some(user_id) = self.protocol().login_user_id(&login_resp) {
                let old_uid = session.user_id();
                session.set_user_id(user_id.to_string());
                info!("Account #{} -> {} (from login response)", old_uid, user_id);
            }
        }
        info!("Account #{} logged in successfully", session.user_id());
        Ok(login_resp)
    }

    /// The version metadata of a version-check login: the login itself when
    /// it carries it ([`Protocol::login_carries_version_metadata`]: CP, or a
    /// Nuverse login with data, asset and CDN versions), otherwise the login
    /// metadata endpoint (which also moves the data/asset headers).
    pub(super) async fn resolve_login_version_metadata(
        &self,
        api: &ApiGuard<'_>,
        login: LoginResponse,
    ) -> Result<LoginResponse, AppError> {
        if self.protocol().login_carries_version_metadata(&login) {
            return Ok(login);
        }
        self.fetch_nuverse_version_metadata(api).await
    }

    /// Fetch the Nuverse login metadata used by the master updater. CN/TW 6.4 moved
    /// data/asset/CDN versions out of the access-token response and into this
    /// endpoint. This is a metadata probe, not an additional authentication
    /// step, so normal account login and game API calls do not use it. It
    /// spends the session's one-time token like any call, hence the api lock.
    pub(super) async fn fetch_nuverse_version_metadata(
        &self,
        api: &ApiGuard<'_>,
    ) -> Result<LoginResponse, AppError> {
        let session = api.session();
        let Some(path) = self.protocol().metadata_path(&session.user_id()) else {
            return Err(AppError::InvalidServerRegion(
                self.region.as_str().to_string(),
            ));
        };

        let transport = self.transport();
        let url = transport.url(&path);
        let (epoch, route) = transport.active_route();
        let token = session.get_session_token();
        let device_id = self
            .credentials
            .decorate_call(session, epoch, token.as_deref())?;
        let empty_payload: HashMap<String, String> = HashMap::new();
        // `Exchange::Metadata` leaves out X-Data-Version / X-Asset-Version:
        // the endpoint reports the current ones, it must not be told the old
        // ones. The transport stores the rotated token.
        let request = GameRequest {
            exchange: Exchange::Metadata,
            method: reqwest::Method::POST,
            url,
            device_id: device_id.as_deref(),
            token: token.as_deref(),
            query: None,
            body: Some(Bytes::from(self.cryptor().pack(&empty_payload)?)),
            timeout: None,
            header_timeout: None,
        };
        let resp = transport
            .send(route, None, session, request)
            .await
            .map_err(SendFailure::into_app_error)?;
        let metadata: LoginResponse = self.handle_response(resp).await?;
        self.update_version_headers_from_login(&metadata);
        Ok(metadata)
    }
}
