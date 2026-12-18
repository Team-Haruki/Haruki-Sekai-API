//! The session pool: account reloads from the credential source, the
//! account watcher and pollers, and session selection.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value as JsonValue;
use tracing::{error, info, warn};

use crate::client::account::SekaiAccount;
use crate::client::credentials::{Load, Updates};
use crate::client::session::AccountSession;
use crate::error::AppError;

use super::SekaiClient;

impl SekaiClient {
    /// Load the region's accounts again from its credential source
    /// (`CredentialSource::load`). A Provider source refreshes the
    /// credentials inside the existing sessions. A file source reads the
    /// account set: a session whose account is unchanged is kept as it is
    /// (its token included), new and changed accounts get new sessions, and
    /// removed ones leave the pool. Sources that log in at load
    /// (`logs_in_at_load`) log the new sessions in, and the kept ones that
    /// have to log in again; the others stay logged out until first use.
    pub async fn reload_accounts(&self) -> Result<(), AppError> {
        let _reload = self.reload_lock.lock().await;
        let current = self.sessions.read().clone();
        let (accounts, json_file_count) = match self.credentials.load(&current).await? {
            Load::InPlace => return Ok(()),
            Load::Accounts { accounts, files } => (accounts, files),
        };
        let region = self.region.as_str().to_uppercase();
        if accounts.is_empty() {
            if json_file_count > 0 {
                // Account files exist but none parsed — likely a transient state
                // (mid-upload, bad deploy). Keep serving with the existing pool
                // instead of swapping in an empty one.
                error!(
                    "{} All {} account file(s) in {} failed to parse; keeping {} existing session(s)",
                    region, json_file_count, self.config().account_dir, current.len()
                );
                return Ok(());
            }
            warn!(
                "{} No accounts found in {}",
                region,
                self.config().account_dir
            );
        }

        // Build the new session set off to the side, keeping every session
        // whose account is unchanged. The existing sessions keep serving
        // traffic the whole time, so there is no empty-pool window and no
        // need to park inbound requests.
        let mut unclaimed: Vec<Option<&Arc<AccountSession>>> = current.iter().map(Some).collect();
        let loaded: Vec<Loaded> = accounts
            .into_iter()
            .filter_map(|account| {
                if self.protocol().login_needs_user_id() && account.user_id().is_empty() {
                    warn!("{} Skipping account with empty user_id", region);
                    return None;
                }
                let kept = unclaimed
                    .iter_mut()
                    .find(|slot| slot.is_some_and(|session| session.loaded_from(&account)))
                    .and_then(Option::take);
                Some(match kept {
                    Some(session) => Loaded {
                        session: session.clone(),
                        kept: true,
                    },
                    None => Loaded {
                        session: Arc::new(AccountSession::new(account)),
                        kept: false,
                    },
                })
            })
            .collect();

        // The account set changed (or the node just started): give logins a
        // fresh attempt regardless of what the gate concluded before. A
        // reload that finds the same set with nothing to log in (the
        // standby's watcher reload right after a push) leaves the gate and
        // the futility verdict alone: reopening them would let logins out
        // again from a route that was just found blocked.
        let same_set = loaded.len() == current.len() && loaded.iter().all(|entry| entry.kept);
        let logins_due = self.credentials.logs_in_at_load() && {
            let epoch = self.egress.epoch();
            loaded
                .iter()
                .any(|entry| entry.session.needs_login_on(epoch))
        };
        if !same_set || logins_due {
            self.egress.reset_gate();
        }
        let epoch_before = self.egress.epoch();
        let new_sessions = if self.credentials.logs_in_at_load() {
            self.login_loaded(loaded, epoch_before, &region).await
        } else {
            // Standby: the master is logged in with these accounts, and a
            // second login would displace its sessions. New accounts stay
            // logged out until a request actually needs one; kept sessions
            // keep whatever they have.
            loaded
                .into_iter()
                .map(|entry| {
                    if !entry.kept {
                        entry.session.invalidate();
                    }
                    entry.session
                })
                .collect()
        };

        let count = new_sessions.len();
        // Counted on the final pool: a kept session whose login failed on
        // its own was dropped after all.
        let kept = new_sessions
            .iter()
            .filter(|new| current.iter().any(|old| Arc::ptr_eq(new, old)))
            .count();
        let unchanged = count == current.len()
            && new_sessions
                .iter()
                .zip(&current)
                .all(|(new, old)| Arc::ptr_eq(new, old));
        if !unchanged {
            let mut sessions = self.sessions.write();
            *sessions = new_sessions;
            self.session_index.store(0, Ordering::SeqCst);
        }
        info!(
            "{} Accounts reloaded, {} sessions active ({} unchanged)",
            region, count, kept
        );
        self.accounts_changed.notify_one();
        Ok(())
    }

    /// Log in the loaded sessions that need it (new ones, and kept ones
    /// without a usable login) and decide which ones enter the pool.
    ///
    /// An account is dropped only when its failure is its own: some other
    /// account logged in, and the error is not a transient one. When every
    /// login fails, the cause is the route or our app identity (a blocked
    /// egress IP answers 403 for all of them), so the accounts are kept
    /// without a token and log in on first use. Dropping them would leave
    /// the pool empty until the next account-file change or a restart.
    ///
    /// A kept session that is logged in is not logged in again. When the
    /// logins here leave the decision open (an account failed on what may be
    /// its own, nothing logged in), kept sessions log in one at a time until
    /// one succeeds: that is the "other account" the rule needs, exactly as
    /// when a reload logged every account in. The witnesses stop early when
    /// they cannot decide anything (the login gate closed, or a witness
    /// failed transiently): the open decision keeps every account, which is
    /// the safe side, and the reload does not hold `reload_lock` for one
    /// request timeout per kept account.
    ///
    /// Whenever the egress route moved during these logins (a login's
    /// failure streak made the region switch to a standby), every failure
    /// is retried on the new route before the accounts are judged: it was
    /// observed on the route just left.
    pub(super) async fn login_loaded(
        &self,
        loaded: Vec<Loaded>,
        epoch_before: u64,
        region: &str,
    ) -> Vec<Arc<AccountSession>> {
        let epoch = self.egress.epoch();
        let mut outcomes: Vec<Option<Option<AppError>>> = vec![None; loaded.len()];
        let to_log_in: Vec<usize> = (0..loaded.len())
            .filter(|&index| {
                let entry = &loaded[index];
                !entry.kept || entry.session.needs_login_on(epoch)
            })
            .collect();
        let entries = &loaded;
        let results: Vec<Option<AppError>> = futures::future::join_all(
            to_log_in
                .iter()
                .map(|&index| async move { self.login(&entries[index].session).await.err() }),
        )
        .await;
        for (&index, result) in to_log_in.iter().zip(results) {
            outcomes[index] = Some(result);
        }
        self.retry_failed_logins_if_moved(entries, &mut outcomes, epoch_before)
            .await;

        let any_logged_in = |outcomes: &[Option<Option<AppError>>]| {
            outcomes.iter().any(|outcome| matches!(outcome, Some(None)))
        };
        let undecided = outcomes.iter().any(
            |outcome| matches!(outcome, Some(Some(error)) if !login_failure_is_transient(error)),
        );
        if undecided && !any_logged_in(&outcomes) {
            let witness_epoch = self.egress.epoch();
            for index in 0..loaded.len() {
                if outcomes[index].is_some() {
                    continue;
                }
                if self.egress.is_gated() {
                    // Behind a closed gate a witness only fails fast (or
                    // spends the gate's one probe): it cannot decide.
                    break;
                }
                let outcome = self.login(&loaded[index].session).await.err();
                let stop = match &outcome {
                    None => true,
                    Some(error) => login_failure_is_transient(error),
                };
                outcomes[index] = Some(outcome);
                if stop {
                    break;
                }
            }
            self.retry_failed_logins_if_moved(entries, &mut outcomes, witness_epoch)
                .await;
        }

        let any_logged_in = any_logged_in(&outcomes);
        let mut new_sessions: Vec<Arc<AccountSession>> = Vec::with_capacity(loaded.len());
        for (entry, outcome) in loaded.into_iter().zip(outcomes) {
            let session = entry.session;
            match outcome {
                // Kept as it was, or logged in.
                None | Some(None) => new_sessions.push(session),
                Some(Some(e)) if login_failure_is_transient(&e) || !any_logged_in => {
                    warn!(
                        "{} Account #{} login failed ({}), keeping for lazy relogin",
                        region,
                        session.user_id(),
                        e
                    );
                    session.invalidate();
                    new_sessions.push(session);
                }
                Some(Some(e)) => error!(
                    "{} Failed to login account #{}: {}",
                    region,
                    session.user_id(),
                    e
                ),
            }
        }
        new_sessions
    }

    /// When the egress epoch moved past `since`, log in again every loaded
    /// session whose login failed (concurrently), and record the new
    /// outcomes.
    pub(super) async fn retry_failed_logins_if_moved(
        &self,
        loaded: &[Loaded],
        outcomes: &mut [Option<Option<AppError>>],
        since: u64,
    ) {
        if self.egress.epoch() == since {
            return;
        }
        let failed: Vec<usize> = (0..outcomes.len())
            .filter(|&index| matches!(outcomes[index], Some(Some(_))))
            .collect();
        let retried: Vec<Option<AppError>> = futures::future::join_all(
            failed
                .iter()
                .map(|&index| async move { self.login(&loaded[index].session).await.err() }),
        )
        .await;
        for (&index, result) in failed.iter().zip(retried) {
            outcomes[index] = Some(result);
        }
    }

    /// Resolves after the next account reload.
    pub async fn accounts_changed(&self) {
        self.accounts_changed.notified().await;
    }

    /// The raw JSON objects of this node's account files, for pushing to
    /// standby nodes, with the number of `.json` files seen. Zero files in an
    /// existing directory is a confirmed empty set (the operator removed the
    /// accounts); files that yield no usable account are not. Holds
    /// credentials: never log the result.
    pub fn export_accounts(&self) -> Result<(Vec<JsonValue>, Option<usize>), AppError> {
        self.credentials.export()
    }

    /// Store an account set pushed by the master (`POST /internal/accounts`)
    /// as this region's only account file, and load it. Returns whether it
    /// differed from what was stored. An empty set is refused unless `clear`
    /// says the master really has no accounts left; then the stored set is
    /// removed, so a standby cannot keep serving with accounts the operator
    /// took away.
    pub async fn import_accounts(
        &self,
        accounts: &[JsonValue],
        clear: bool,
    ) -> Result<bool, AppError> {
        let changed = self.credentials.import(accounts, clear).await?;
        // Load here rather than leaving it to the account watcher: the push
        // is acknowledged to the master, which will not send an identical
        // set again, so the sessions must exist once this returns. The
        // watcher's reload that follows keeps every session as it is.
        if changed || self.session_count() != accounts.len() {
            self.reload_accounts().await?;
        }
        Ok(changed)
    }

    pub fn start_account_updates(self: Arc<Self>) -> Result<(), AppError> {
        let interval = match self.credentials.updates() {
            Updates::WatchDirectory => return self.start_file_watcher(),
            Updates::Poll(interval) => interval,
        };
        for session in self.sessions.read().iter() {
            let session = Arc::clone(session);
            let client = Arc::downgrade(&self);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(interval).await;
                    let Some(client) = client.upgrade() else {
                        break;
                    };
                    client.credentials.refresh(&session).await;
                }
            });
        }
        Ok(())
    }

    pub fn start_file_watcher(self: Arc<Self>) -> Result<(), AppError> {
        use notify::{Config, PollWatcher, RecursiveMode, Watcher};
        use std::sync::mpsc::channel;

        let account_dir = self.config().account_dir.clone();
        if account_dir.is_empty() || !Path::new(&account_dir).exists() {
            warn!(
                "{} Account directory not found: {}, skipping file watcher",
                self.region.as_str().to_uppercase(),
                account_dir
            );
            return Ok(());
        }
        let (tx, rx) = channel();
        let config = Config::default().with_poll_interval(Duration::from_secs(5));
        let mut watcher = PollWatcher::new(tx, config)
            .map_err(|e| AppError::Internal(format!("Failed to create file watcher: {}", e)))?;
        watcher
            .watch(Path::new(&account_dir), RecursiveMode::NonRecursive)
            .map_err(|e| AppError::Internal(format!("Failed to watch directory: {}", e)))?;
        let client = self.clone();
        let region_str = self.region.as_str().to_uppercase();
        // Run reloads on the main multi-threaded runtime via its Handle, instead of
        // building a dedicated current-thread runtime per region (which left 5 idle
        // runtimes alive for the process lifetime).
        let handle = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            watch_account_directory(watcher, rx, client, handle, region_str, account_dir);
        });
        Ok(())
    }

    #[must_use]
    pub fn get_session(&self) -> Option<Arc<AccountSession>> {
        let sessions = self.sessions.read();
        let len = sessions.len();
        if len == 0 {
            return None;
        }
        let start = self.session_index.fetch_add(1, Ordering::Relaxed) % len;
        let now = chrono::Utc::now().timestamp();
        let mut busy = None;
        // Prefer an idle account: because the rolling one-time token forces each
        // account's calls to serialize (api_lock held across the request), blind
        // round-robin can queue a request behind an account that is mid-call or
        // retrying while others sit idle. Scan from the round-robin cursor and pick
        // the first account whose lock is free; fall back to the cursor slot if all
        // are busy. This is only a hint (the guard is dropped immediately and the
        // real lock is taken later), so there is no deadlock and the TOCTOU window
        // is negligible — there is no .await between here and lock acquisition.
        for i in 0..len {
            let idx = (start + i) % len;
            let session = &sessions[idx];
            if session.is_usable(now) {
                if session.try_reserve() {
                    return Some(session.clone());
                }
                busy.get_or_insert(session);
            }
        }
        busy.cloned()
    }

    /// The sessions that can take a call now (a deferred or expired
    /// Provider credential cannot; a file account always can).
    pub fn session_count(&self) -> usize {
        let now = chrono::Utc::now().timestamp();
        self.sessions
            .read()
            .iter()
            .filter(|session| session.is_usable(now))
            .count()
    }

    /// Require every session except `keep` to log in again before its next
    /// call. Used after an egress switch: a token minted on the old route is
    /// not reused from the new IP.
    pub(super) fn invalidate_sessions_except(&self, keep: Option<&AccountSession>) {
        for session in self.sessions.read().iter() {
            if keep.is_none_or(|kept| kept.key() != session.key()) {
                session.invalidate_for_switch();
            }
        }
    }
}

/// A session of a reload's account set: `kept` from the pool (its account
/// is unchanged), or new.
pub(super) struct Loaded {
    session: Arc<AccountSession>,
    kept: bool,
}

/// Whether a login failure during an account reload indicts the path to the
/// game server rather than the account itself. Transient failures keep the
/// account in the session pool for lazy relogin on first use; anything else
/// (403s, malformed responses) is treated as bad account data and dropped
/// when another account did log in, since a dead account kept in rotation
/// would fail requests that healthy accounts could serve.
pub(super) fn login_failure_is_transient(e: &AppError) -> bool {
    matches!(
        e,
        AppError::NetworkError(_)
            | AppError::InvalidHttpStatus(_)
            | AppError::UnderMaintenance
            | AppError::UpgradeRequired
            | AppError::CookieExpired
            | AppError::IoError(_)
            | AppError::Internal(_)
    )
}

pub(super) fn watch_account_directory(
    _watcher: notify::PollWatcher,
    events: std::sync::mpsc::Receiver<notify::Result<notify::Event>>,
    client: Arc<SekaiClient>,
    handle: tokio::runtime::Handle,
    region: String,
    account_dir: String,
) {
    info!(
        "{} File watcher started for {} (polling mode, 5s interval)",
        region, account_dir
    );
    while wait_for_account_change(&events, &region) {
        if !wait_for_quiet_directory(&events, Duration::from_secs(2)) {
            return;
        }
        info!(
            "{} Account directory settled, reloading accounts once",
            region
        );
        let client = client.clone();
        handle.block_on(async {
            if let Err(e) = client.reload_accounts().await {
                error!("{} Failed to reload accounts: {}", region, e);
            }
        });
    }
}

pub(super) fn wait_for_account_change(
    events: &std::sync::mpsc::Receiver<notify::Result<notify::Event>>,
    region: &str,
) -> bool {
    loop {
        match events.recv() {
            Ok(Ok(event)) if is_account_change(&event.kind) => {
                info!("{} Account file change detected: {:?}", region, event.paths);
                return true;
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => error!("{} File watcher error: {}", region, e),
            Err(_) => return false,
        }
    }
}

pub(super) fn is_account_change(kind: &notify::EventKind) -> bool {
    use notify::EventKind;
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    )
}

pub(super) fn wait_for_quiet_directory(
    events: &std::sync::mpsc::Receiver<notify::Result<notify::Event>>,
    debounce: Duration,
) -> bool {
    loop {
        match events.recv_timeout(debounce) {
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return true,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
}
