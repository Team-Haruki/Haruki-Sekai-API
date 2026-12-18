//! Game-call recovery: one driver for every game API call that recovers
//! (decoded JSON and raw byte relay alike).
//!
//! A call is sent, its answer classified by [`classify_status`] (the one
//! status table, shared with logins and every other decoded response), and a
//! recoverable rejection handled by [`SekaiClient::recover`]: 403 relogs in,
//! XML-403 refreshes the cookies, 426 re-reads the version file and relogs in
//! (waiting once for an app version update unless the login gate is closed).
//! The two response modes differ only in what they read from an answer:
//! [`Decoded`] reads and decodes the body, [`Raw`] hands the response on
//! unread.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use reqwest::Response;
use serde_json::Value as JsonValue;
use tracing::{error, warn};

use super::calls::{SendTimeouts, Sent, Target};
use super::login::LoginCause;
use super::SekaiClient;
use crate::client::session::{AccountSession, ApiGuard, LoginGuard};
use crate::client::RawTimeouts;
use crate::error::{AppError, SekaiHttpStatus};
use crate::telemetry::{self, AccountLock, LockPurpose, ReloginTrigger};

/// Attempts a call gets, recoveries included.
const MAX_ATTEMPTS: u32 = 4;
/// Pause between a recovery and the retry.
const RETRY_PAUSE: Duration = Duration::from_secs(1);
/// How long a 426 recovery whose own login was refused with 426 waits for an
/// app version update before it re-reads the version file and logs in once
/// more.
pub(super) const UPGRADE_RETRY_WAIT: Duration = Duration::from_secs(10);
/// How long the body of a rejection (a status classified without being an
/// answer) is read, on both paths: only for the error message, so an error
/// page that stalls must not hold the caller for a request's total bound
/// (a raw GET's is sized for a master split). A body that does not arrive
/// in time is reported empty.
pub(super) const REJECTION_BODY_WAIT: Duration = Duration::from_secs(10);

/// What a game answer's status and content type (lowercase) say, before its
/// body is looked at.
#[derive(Debug)]
pub(super) enum StatusClass {
    /// A game answer: 200/400/404/409 as octet-stream. The body is the
    /// result (a game-level error included).
    Answer,
    /// A rejection a recovery may cure: `SessionError` (403 octet-stream),
    /// `UpgradeRequired` (426 octet-stream), `CookieExpired` (403 XML).
    Recover(AppError),
    /// A terminal error that needs no body: `UnderMaintenance` (503, any
    /// type) or `InvalidHttpStatus` (a status the game never answers with,
    /// such as a proxy's 502/504/429; a target fault, so routers fail over).
    Fail(AppError),
    /// A terminal error reported with the response body
    /// (`AppError::Unknown`): 500, and every other known status that does
    /// not come as octet-stream.
    FailWithBody,
}

/// Classify a game answer. The one table for every game response: decoded
/// and raw calls, logins and the login metadata must never disagree about a
/// status, because the class decides recovery and node failover.
pub(super) fn classify_status(status: u16, content_type: &str) -> StatusClass {
    let sekai_status = match SekaiHttpStatus::from_code(status) {
        Ok(sekai_status) => sekai_status,
        Err(invalid) => return StatusClass::Fail(invalid),
    };
    if content_type.contains("octet-stream") || content_type.contains("binary") {
        return match sekai_status {
            SekaiHttpStatus::Ok
            | SekaiHttpStatus::ClientError
            | SekaiHttpStatus::NotFound
            | SekaiHttpStatus::Conflict => StatusClass::Answer,
            SekaiHttpStatus::SessionError => StatusClass::Recover(AppError::SessionError),
            SekaiHttpStatus::GameUpgrade => StatusClass::Recover(AppError::UpgradeRequired),
            SekaiHttpStatus::UnderMaintenance => StatusClass::Fail(AppError::UnderMaintenance),
            SekaiHttpStatus::ServerError => StatusClass::FailWithBody,
        };
    }
    match sekai_status {
        SekaiHttpStatus::UnderMaintenance => StatusClass::Fail(AppError::UnderMaintenance),
        SekaiHttpStatus::SessionError if content_type.contains("xml") => {
            StatusClass::Recover(AppError::CookieExpired)
        }
        _ => StatusClass::FailWithBody,
    }
}

/// The lowercase content type of a response.
pub(super) fn content_type(resp: &Response) -> String {
    resp.headers()
        .get("content-type")
        .and_then(|header| header.to_str().ok())
        .unwrap_or_default()
        .to_lowercase()
}

/// One answer as the driver sees it.
pub(super) enum Attempt<T> {
    /// The call went through; the mode's output.
    Done(T),
    /// A rejection to recover from (see [`StatusClass::Recover`]).
    Recover(AppError),
}

/// What a game call reads from an answer. Classification is the same for
/// every mode ([`classify_status`]); a mode decides only how much of the body
/// it reads and when.
pub(super) trait ResponseMode: Sync {
    type Output: Send;

    /// Client-side bounds of each attempt.
    fn timeouts(&self) -> SendTimeouts;

    /// Classify an answer and read what the mode returns from it.
    fn read<'a>(
        &'a self,
        client: &'a SekaiClient,
        resp: Response,
    ) -> impl Future<Output = Result<Attempt<Self::Output>, AppError>> + Send + 'a;

    /// The error of a call that ran out of attempts.
    fn gave_up(&self, attempts: u32) -> AppError;
}

/// Decoded calls (`get_game_api`, `post_game_api_body`): an answer's body
/// is read whole and decoded into JSON with the game's status; a
/// rejection's body is read only for its message, as on the raw path
/// ([`SekaiClient::read_game_response`]).
pub(super) struct Decoded;

impl ResponseMode for Decoded {
    type Output = (JsonValue, u16);

    fn timeouts(&self) -> SendTimeouts {
        SendTimeouts::default()
    }

    fn read<'a>(
        &'a self,
        client: &'a SekaiClient,
        resp: Response,
    ) -> impl Future<Output = Result<Attempt<Self::Output>, AppError>> + Send + 'a {
        client.read_game_response(resp, |body| Ok(client.cryptor().unpack_value(body)?))
    }

    fn gave_up(&self, attempts: u32) -> AppError {
        AppError::Internal(format!(
            "Game API call gave up after {} session recovery attempts",
            attempts
        ))
    }
}

/// Raw GETs (`get_game_api_raw`): an answer is returned with its encrypted
/// body unread, for streaming to a file or a peer. The body of a rejection
/// is read only for the error message, within the header bound.
pub(super) struct Raw(pub(super) RawTimeouts);

impl ResponseMode for Raw {
    type Output = Response;

    fn timeouts(&self) -> SendTimeouts {
        SendTimeouts {
            total: Some(self.0.total),
            headers: Some(self.0.headers),
        }
    }

    fn read<'a>(
        &'a self,
        client: &'a SekaiClient,
        resp: Response,
    ) -> impl Future<Output = Result<Attempt<Self::Output>, AppError>> + Send + 'a {
        // The request's total timeout is a hard cap sized for a master
        // split; the rejection's body gets the shorter of the header bound
        // and the rejection bound.
        let body_wait = self.0.headers.min(client.rejection_body_wait);
        async move {
            let status = resp.status().as_u16();
            match classify_status(status, &content_type(&resp)) {
                StatusClass::Answer => Ok(Attempt::Done(resp)),
                StatusClass::Recover(error) => Ok(Attempt::Recover(error)),
                StatusClass::Fail(error) => Err(error),
                StatusClass::FailWithBody => Err(AppError::Unknown {
                    status,
                    body: rejection_body(resp, body_wait).await,
                }),
            }
        }
    }

    fn gave_up(&self, attempts: u32) -> AppError {
        AppError::Internal(format!(
            "Raw game GET gave up after {} recovery attempts",
            attempts
        ))
    }
}

/// Sends a game call on one account and runs the recovery state machine
/// around it: retry after a recovery, single-flight relogin (the `Sent`
/// snapshot), futility (the same rejection right after this request's own
/// relogin gives up and counts toward the login gate).
pub(super) struct RecoveryDriver<'a, M> {
    client: &'a SekaiClient,
    session: &'a AccountSession,
    mode: M,
}

impl<'a, M: ResponseMode> RecoveryDriver<'a, M> {
    pub(super) fn new(client: &'a SekaiClient, session: &'a AccountSession, mode: M) -> Self {
        Self {
            client,
            session,
            mode,
        }
    }

    /// The answer, and what the attempt that got it was sent with (its data
    /// version is the version of the data in the answer).
    pub(super) async fn run<T: serde::Serialize>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&T>,
        params: Option<&HashMap<String, String>>,
    ) -> Result<(M::Output, Sent), AppError> {
        let client = self.client;
        // Kind of the error the previous attempt recovered from. Meeting it
        // again right after a successful relogin means relogin does not help,
        // and repeating it would only add logins.
        let mut recovered: Option<&'static str> = None;
        for _ in 0..MAX_ATTEMPTS {
            let epoch = client.egress.epoch();
            let (resp, sent) = client
                .send_api(
                    self.session,
                    method.clone(),
                    Target::Api(path),
                    body,
                    params,
                    self.mode.timeouts(),
                )
                .await?;
            match self.mode.read(client, resp).await? {
                Attempt::Done(output) => {
                    client.egress.note_api_success(epoch);
                    return Ok((output, sent));
                }
                Attempt::Recover(error) => {
                    let kind = error.kind();
                    let relogin_kind =
                        matches!(error, AppError::SessionError | AppError::UpgradeRequired);
                    if relogin_kind && recovered == Some(kind) {
                        return Err(client.futile_recovery(self.session, error));
                    }
                    // Only a relogin this request performed can be futile; a
                    // retry riding on another request's recovery is not.
                    if client.recover(self.session, error, &sent).await? {
                        recovered = Some(kind);
                    }
                }
            }
            tokio::time::sleep(RETRY_PAUSE).await;
        }
        Err(self.mode.gave_up(MAX_ATTEMPTS))
    }
}

/// The body of a rejection, for its error message only: read within `wait`,
/// empty when it fails or does not arrive in time. The class of the
/// rejection is its status's ([`classify_status`]), never the read's.
async fn rejection_body(resp: Response, wait: Duration) -> String {
    let body = tokio::time::timeout(wait, resp.bytes())
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    String::from_utf8_lossy(&body).into_owned()
}

/// The error a recovery (or the login before a session's first use) whose
/// login failed with `error` reports. Maintenance
/// stays maintenance: it is the game's state, not this node's, so a router
/// must not fail over on it (the next node would be in maintenance too).
/// Everything else keeps the class of the rejection being recovered from
/// (`fallback`), which routers treat as a target fault.
pub(super) fn relogin_failure(error: AppError, fallback: AppError) -> AppError {
    match error {
        AppError::UnderMaintenance => AppError::UnderMaintenance,
        _ => fallback,
    }
}

impl SekaiClient {
    /// Classify a game answer and read it: an answer's body whole, decoded
    /// with `decode`; a rejection's only for its message (within
    /// [`REJECTION_BODY_WAIT`]). The decoded half of every response read
    /// (game calls, logins, the login metadata).
    ///
    /// The status decides the class before the body is looked at, as on the
    /// raw path: a body that cannot be read is a `NetworkError` only for an
    /// answer (there is nothing to decode); a rejection keeps its class
    /// (a 503 stays maintenance, a 403 is recovered, a 500 is `Unknown`
    /// with an empty body).
    pub(super) async fn read_game_response<R>(
        &self,
        resp: Response,
        decode: impl FnOnce(&[u8]) -> Result<R, AppError>,
    ) -> Result<Attempt<(R, u16)>, AppError> {
        let status = resp.status().as_u16();
        let content_type = content_type(&resp);
        // A rejection's body is read (and so drained: its connection stays
        // reusable) within the bound; only `FailWithBody` keeps its text.
        let wait = self.rejection_body_wait;
        match classify_status(status, &content_type) {
            StatusClass::Answer => {}
            StatusClass::Recover(error) => {
                rejection_body(resp, wait).await;
                return Ok(Attempt::Recover(error));
            }
            StatusClass::Fail(error) => {
                rejection_body(resp, wait).await;
                return Err(error);
            }
            StatusClass::FailWithBody => {
                let body = rejection_body(resp, wait).await;
                return Err(AppError::Unknown { status, body });
            }
        }
        let content_encoding = resp
            .headers()
            .get("content-encoding")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = resp
            .bytes()
            .await
            .map_err(|e| {
                let is_timeout = e.is_timeout();
                AppError::NetworkError(format!(
                    "failed to read response body (status={}, content-type={}, content-encoding={}, timeout={}): {}",
                    status, content_type, content_encoding, is_timeout, e
                ))
            })?;
        Ok(Attempt::Done((decode(&body)?, status)))
    }

    /// Recover from a rejection of a call sent with `sent`. Returns whether
    /// this call logged in; `false` means another request already did the
    /// work (or there was no login: a cookie refresh), so a plain retry is
    /// enough.
    pub(super) async fn recover(
        &self,
        session: &AccountSession,
        error: AppError,
        sent: &Sent,
    ) -> Result<bool, AppError> {
        match error {
            AppError::SessionError => self.recover_session(session, sent).await,
            AppError::UpgradeRequired => self.recover_upgrade(session, sent).await,
            AppError::CookieExpired => self.recover_cookies().await.map(|()| false),
            other => Err(other),
        }
    }

    /// The account's login lock for a recovery, the wait recorded.
    pub(super) async fn lock_login_for_recovery<'a>(
        &self,
        session: &'a AccountSession,
    ) -> LoginGuard<'a> {
        telemetry::timed_lock(
            self.region,
            AccountLock::Login,
            LockPurpose::Recovery,
            session.lock_login(),
        )
        .await
    }

    /// The api lock under a recovery's login lock, the wait recorded.
    pub(super) async fn lock_api_for_recovery<'g>(
        &self,
        login_guard: &'g LoginGuard<'_>,
    ) -> ApiGuard<'g> {
        telemetry::timed_lock(
            self.region,
            AccountLock::Api,
            LockPurpose::Recovery,
            login_guard.lock_api(),
        )
        .await
    }

    /// The game rejected a call with `error` again right after the session
    /// recovered from it. Count it toward the login gate and give up on this
    /// request.
    pub(super) fn futile_recovery(&self, session: &AccountSession, error: AppError) -> AppError {
        telemetry::futile_recovery(self.region, &error);
        warn!(
            "{} Account #{} still rejected ({}) right after recovering",
            self.region.as_str().to_uppercase(),
            session.user_id(),
            error
        );
        self.egress.note_futile(
            self.egress.epoch(),
            session.key(),
            &error,
            self.session_count(),
        );
        error
    }

    /// Recover from a 403 on a call sent with `sent`. Returns whether this
    /// call logged in; `false` means another request already replaced the
    /// token the failed call used, so a plain retry is enough. A failed
    /// relogin is a `SessionError`, or `UnderMaintenance` when the game is in
    /// maintenance.
    pub(super) async fn recover_session(
        &self,
        session: &AccountSession,
        sent: &Sent,
    ) -> Result<bool, AppError> {
        let login_guard = self.lock_login_for_recovery(session).await;
        let api = self.lock_api_for_recovery(&login_guard).await;
        if session.get_session_token() != sent.token {
            return Ok(false);
        }
        warn!(
            "{} Session expired, re-logging in...",
            self.region.as_str().to_uppercase()
        );
        telemetry::relogin(self.region, ReloginTrigger::Session);
        self.login_locked(&api, LoginCause::Relogin)
            .await
            .map(|_| true)
            .map_err(|e| {
                error!(
                    "{} Re-login failed: {}",
                    self.region.as_str().to_uppercase(),
                    e
                );
                relogin_failure(e, AppError::SessionError)
            })
    }

    pub(super) async fn recover_cookies(&self) -> Result<(), AppError> {
        if !self.config().require_cookies {
            return Err(AppError::CookieExpired);
        }
        warn!(
            "{} Cookies expired, refreshing...",
            self.region.as_str().to_uppercase()
        );
        let cookie_before = self.headers.lock().get("Cookie").cloned();
        let _guard = self.cookie_lock.lock().await;
        if self.headers.lock().get("Cookie").cloned() == cookie_before {
            telemetry::relogin(self.region, ReloginTrigger::Cookies);
            self.refresh_cookies().await?;
        }
        Ok(())
    }

    /// Recover from a 426 on a call sent with `sent`. Returns whether this
    /// call logged in; `false` means the failed call went out with versions
    /// or a token that another request has replaced since, so a plain retry
    /// is enough. That keeps a data update to about one relogin per account
    /// in flight instead of one per request. A failed relogin is an
    /// `UpgradeRequired`, or `UnderMaintenance` when the game is in
    /// maintenance.
    pub(super) async fn recover_upgrade(
        &self,
        session: &AccountSession,
        sent: &Sent,
    ) -> Result<bool, AppError> {
        let login_guard = self.lock_login_for_recovery(session).await;
        let login = {
            let api = self.lock_api_for_recovery(&login_guard).await;
            if self.data_version_header() != sent.data_version
                || session.get_session_token() != sent.token
            {
                return Ok(false);
            }
            warn!(
                "{} Server upgrade required, refreshing version and re-logging in...",
                self.region.as_str().to_uppercase()
            );
            telemetry::relogin(self.region, ReloginTrigger::Upgrade);
            self.refresh_version().await?;
            self.login_locked(&api, LoginCause::Relogin).await
        };
        match login {
            Ok(login) => self.adopt_login_versions(&login_guard, login).await,
            // With the gate closed the login was not attempted, so waiting
            // for an app version update here would only stall the request.
            Err(AppError::UpgradeRequired) if self.egress.is_gated() => {
                return Err(AppError::UpgradeRequired);
            }
            Err(AppError::UpgradeRequired) => self.retry_upgrade_login(&login_guard).await?,
            Err(e) => {
                error!(
                    "{} Re-login after version refresh failed: {}",
                    self.region.as_str().to_uppercase(),
                    e
                );
                return Err(relogin_failure(e, AppError::UpgradeRequired));
            }
        }
        Ok(true)
    }

    /// Put the data/asset versions of a fresh login into the request headers.
    /// Nuverse logins since 6.4 no longer carry them, so they are read from
    /// the login metadata endpoint instead. Without this a data update leaves
    /// the headers stale: the game answers 426, the relogin succeeds, the
    /// retry is 426 again, and every request repeats that.
    ///
    /// For a caller holding only the account's login lock: the metadata
    /// read takes the api lock under it.
    pub(super) async fn adopt_login_versions(
        &self,
        login_guard: &LoginGuard<'_>,
        login: super::LoginResponse,
    ) {
        if self.login_carries_versions(&login) {
            self.update_version_headers_from_login(&login);
            return;
        }
        // The fetch spends the session's one-time token like any call, so it
        // takes the account's api lock (callers hold only the login lock).
        // It updates the headers itself.
        let api = self.lock_api_for_recovery(login_guard).await;
        self.read_versions_after_relogin(&api).await;
    }

    /// [`Self::adopt_login_versions`] for a caller that holds the account's
    /// api lock (a Provider account's login before first use).
    pub(super) async fn adopt_login_versions_locked(
        &self,
        api: &ApiGuard<'_>,
        login: super::LoginResponse,
    ) {
        if self.login_carries_versions(&login) {
            self.update_version_headers_from_login(&login);
            return;
        }
        self.read_versions_after_relogin(api).await;
    }

    /// Whether a login reports the data/asset versions itself (the
    /// protocol's `login_carries_versions`: every CP login; a Nuverse login
    /// only before 6.4).
    pub(super) fn login_carries_versions(&self, login: &super::LoginResponse) -> bool {
        self.protocol().login_carries_versions(login)
    }

    async fn read_versions_after_relogin(&self, api: &ApiGuard<'_>) {
        if let Err(e) = self.fetch_nuverse_version_metadata(api).await {
            warn!(
                "{} Could not read versions after re-login: {}",
                self.region.as_str().to_uppercase(),
                e
            );
        }
    }

    async fn retry_upgrade_login(&self, login_guard: &LoginGuard<'_>) -> Result<(), AppError> {
        warn!(
            "{} Login returned 426, waiting for app version update...",
            self.region.as_str().to_uppercase()
        );
        tokio::time::sleep(self.upgrade_retry_wait).await;
        self.refresh_version().await?;
        telemetry::relogin(self.region, ReloginTrigger::Upgrade);
        let login = {
            let api = self.lock_api_for_recovery(login_guard).await;
            self.login_locked(&api, LoginCause::Relogin).await
        };
        match login {
            Ok(login) => {
                self.adopt_login_versions(login_guard, login).await;
                Ok(())
            }
            Err(e) => {
                error!(
                    "{} Re-login after waiting for app update failed: {}",
                    self.region.as_str().to_uppercase(),
                    e
                );
                Err(relogin_failure(e, AppError::UpgradeRequired))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(status: u16, content_type: &str) -> String {
        match classify_status(status, content_type) {
            StatusClass::Answer => "answer".to_string(),
            StatusClass::Recover(error) => format!("recover:{}", error.kind()),
            StatusClass::Fail(AppError::InvalidHttpStatus(code)) => format!("invalid:{code}"),
            StatusClass::Fail(error) => format!("fail:{}", error.kind()),
            StatusClass::FailWithBody => "unknown".to_string(),
        }
    }

    // The status table every game response goes through. Pinned whole:
    // a class decides recovery (relogin, cookies, version refresh) and, for
    // terminal errors, whether a router fails over to the next node.
    #[test]
    fn classifies_every_status_and_content_type() {
        let octet = "application/octet-stream";
        let cases = [
            (200, octet, "answer"),
            (400, octet, "answer"),
            (404, octet, "answer"),
            (409, octet, "answer"),
            (200, "binary/octet", "answer"),
            (403, octet, "recover:session_error"),
            (426, octet, "recover:upgrade_required"),
            (503, octet, "fail:under_maintenance"),
            (500, octet, "unknown"),
            (502, octet, "invalid:502"),
            (403, "application/xml", "recover:cookie_expired"),
            (403, "text/xml; charset=utf-8", "recover:cookie_expired"),
            (403, "text/html", "unknown"),
            (503, "text/plain", "fail:under_maintenance"),
            (500, "text/plain", "unknown"),
            (200, "text/plain", "unknown"),
            (426, "text/plain", "unknown"),
            (404, "application/json", "unknown"),
            // Proxy and gateway answers are not game statuses: invalid, a
            // target fault, whatever the content type.
            (502, "text/html", "invalid:502"),
            (504, "text/html", "invalid:504"),
            (429, "text/plain", "invalid:429"),
            (418, "", "invalid:418"),
        ];
        for (status, content_type, expected) in cases {
            assert_eq!(
                class(status, content_type),
                expected,
                "{status} {content_type}"
            );
        }
    }

    #[test]
    fn relogin_failures_keep_maintenance_and_nothing_else() {
        assert!(matches!(
            relogin_failure(AppError::UnderMaintenance, AppError::SessionError),
            AppError::UnderMaintenance
        ));
        assert!(matches!(
            relogin_failure(AppError::UnderMaintenance, AppError::UpgradeRequired),
            AppError::UnderMaintenance
        ));
        for error in [
            AppError::SessionError,
            AppError::UpgradeRequired,
            AppError::CookieExpired,
            AppError::InvalidHttpStatus(500),
            AppError::NetworkError("down".into()),
            AppError::NoAccountError,
        ] {
            assert!(matches!(
                relogin_failure(error.clone(), AppError::SessionError),
                AppError::SessionError
            ));
            assert!(matches!(
                relogin_failure(error, AppError::UpgradeRequired),
                AppError::UpgradeRequired
            ));
        }
    }
}
