use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use super::account::{AccountType, SekaiAccount};
use super::account_provider::ProviderAccount;

enum SessionAccount {
    /// A file account (local or pushed): the account as it is now (a
    /// Nuverse login may move its user id) and as it was loaded.
    Local {
        account: Mutex<AccountType>,
        loaded: AccountType,
    },
    Provider(ProviderAccount),
}

#[derive(Clone)]
pub struct AccountSession {
    account: Arc<SessionAccount>,
    pub session_token: Arc<Mutex<Option<String>>>,
    api_lock: Arc<tokio::sync::Mutex<()>>,
    login_lock: Arc<tokio::sync::Mutex<()>>,
    /// Taken by a CP image fetch before it queues for `api_lock`, so at most
    /// one image is ever in front of a game call on this account.
    image_lock: Arc<tokio::sync::Mutex<()>>,
    /// Set when the session must log in before its next call: it never logged
    /// in, or its token was minted on an egress route the region has left.
    needs_login: Arc<AtomicBool>,
    /// Egress epoch the session last logged in on. A token is only used on
    /// the route it was minted on.
    login_epoch: Arc<AtomicU64>,
    /// Set when the pending login is owed to an egress switch
    /// ([`Self::invalidate_for_switch`]) rather than a first use.
    switched: Arc<AtomicBool>,
}

impl AccountSession {
    pub fn new(account: AccountType) -> Self {
        Self::from_account(SessionAccount::Local {
            loaded: account.clone(),
            account: Mutex::new(account),
        })
    }

    pub(super) fn from_provider(key: String) -> Self {
        let session = Self::from_account(SessionAccount::Provider(ProviderAccount {
            key,
            state: Mutex::default(),
        }));
        session.invalidate();
        session
    }

    fn from_account(account: SessionAccount) -> Self {
        Self {
            account: Arc::new(account),
            session_token: Arc::new(Mutex::new(None)),
            api_lock: Arc::new(tokio::sync::Mutex::new(())),
            login_lock: Arc::new(tokio::sync::Mutex::new(())),
            image_lock: Arc::new(tokio::sync::Mutex::new(())),
            needs_login: Arc::new(AtomicBool::new(false)),
            login_epoch: Arc::new(AtomicU64::new(0)),
            switched: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Stable identity of this account for the lifetime of the session set.
    pub fn key(&self) -> usize {
        Arc::as_ptr(&self.account) as *const () as usize
    }

    /// Drop the token and require a login before the next call.
    pub fn invalidate(&self) {
        self.switched.store(false, Ordering::Release);
        self.set_session_token(None);
        self.needs_login.store(true, Ordering::Release);
    }

    /// [`Self::invalidate`] because the region switched egress routes: the
    /// login it requires is counted as an egress-switch relogin.
    pub fn invalidate_for_switch(&self) {
        self.set_session_token(None);
        self.switched.store(true, Ordering::Release);
        self.needs_login.store(true, Ordering::Release);
    }

    /// Why the login [`Self::needs_login_on`] asks for is owed: an egress
    /// switch (the session was invalidated by one, or its last login was
    /// made on a route the region has left since), else a first use.
    pub fn pending_login_trigger(&self, epoch: u64) -> crate::telemetry::ReloginTrigger {
        use crate::telemetry::ReloginTrigger;
        let stale_route = self.login_epoch.load(Ordering::Acquire) != epoch;
        if !self.needs_login() && stale_route {
            return ReloginTrigger::EgressSwitch;
        }
        if self.switched.load(Ordering::Acquire) {
            ReloginTrigger::EgressSwitch
        } else {
            ReloginTrigger::FirstUse
        }
    }

    pub fn needs_login(&self) -> bool {
        self.needs_login.load(Ordering::Acquire)
    }

    /// Whether the session must log in before a call on `epoch`'s route:
    /// it was invalidated, or its last login belongs to another route (a
    /// login that was still in flight when the region switched).
    pub fn needs_login_on(&self, epoch: u64) -> bool {
        self.needs_login() || self.login_epoch.load(Ordering::Acquire) != epoch
    }

    /// Record a successful login made on `epoch`'s route.
    pub fn mark_logged_in(&self, epoch: u64) {
        self.login_epoch.store(epoch, Ordering::Release);
        self.switched.store(false, Ordering::Release);
        self.needs_login.store(false, Ordering::Release);
    }

    pub fn user_id(&self) -> String {
        match self.account.as_ref() {
            SessionAccount::Local { account, .. } => account.lock().user_id().to_string(),
            SessionAccount::Provider(account) => account
                .state
                .lock()
                .credential()
                .map(|credential| credential.account.user_id.clone())
                .unwrap_or_default(),
        }
    }

    pub fn set_user_id(&self, user_id: String) {
        if let SessionAccount::Local { account, .. } = self.account.as_ref() {
            account.lock().set_user_id(user_id);
        }
    }

    /// Whether this is a file account session loaded from exactly `account`
    /// (whatever its logins changed since): a reload keeps such a session,
    /// with its token, instead of replacing it.
    pub(super) fn loaded_from(&self, account: &AccountType) -> bool {
        match self.account.as_ref() {
            SessionAccount::Local { loaded, .. } => loaded == account,
            SessionAccount::Provider(_) => false,
        }
    }

    pub(super) fn provider(&self) -> Option<&ProviderAccount> {
        match self.account.as_ref() {
            SessionAccount::Provider(account) => Some(account),
            SessionAccount::Local { .. } => None,
        }
    }

    pub(super) fn is_usable(&self, now: i64) -> bool {
        self.provider()
            .is_none_or(|account| account.state.lock().usable(now))
    }

    /// Take the account's api lock alone: a game call (`send_api`, which
    /// logs a Provider account in under it), a version-check login, a
    /// Provider credential swap. Code that needs both locks takes the login
    /// lock first and the api lock from it ([`LoginGuard::lock_api`]); never
    /// take the login lock while holding an [`ApiGuard`]. Client-internal
    /// (as is [`Self::lock_login`]): outside the client, a call goes through
    /// its entry points, which take the locks in that order.
    pub(super) async fn lock_api(&self) -> ApiGuard<'_> {
        ApiGuard {
            session: self,
            _guard: self.api_lock.lock().await,
        }
    }

    /// Non-blocking hint for session selection: true if this account's api_lock is
    /// currently free (no in-flight call). The guard is dropped immediately, so this
    /// only biases routing toward idle accounts; the real lock is taken in
    /// `send_api`.
    #[must_use]
    pub fn try_reserve(&self) -> bool {
        self.api_lock.try_lock().is_ok()
    }

    /// Serializes re-login for a single account so concurrent in-flight requests
    /// that all observe an expired token do not each issue their own login. This
    /// is a dedicated lock (not `api_lock`) because `tokio::sync::Mutex` is not
    /// reentrant and the call being recovered re-acquires `api_lock`. Take the
    /// api lock under it with [`LoginGuard::lock_api`].
    pub(super) async fn lock_login(&self) -> LoginGuard<'_> {
        LoginGuard {
            session: self,
            _guard: self.login_lock.lock().await,
        }
    }

    /// The account's image slot: a CP image fetch holds it while it waits
    /// for and holds the api lock. Images queue here, outside the api lock's
    /// queue, so any number of them (the public image routes take no auth)
    /// put at most one image in front of a game call on the account.
    pub(super) async fn lock_image(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.image_lock.lock().await
    }

    pub fn get_session_token(&self) -> Option<String> {
        self.session_token.lock().clone()
    }

    pub fn set_session_token(&self, token: Option<String>) {
        *self.session_token.lock() = token;
    }

    pub fn dump_account(&self) -> Result<Vec<u8>, crate::error::AppError> {
        match self.account.as_ref() {
            SessionAccount::Local { account, .. } => account.lock().dump(),
            SessionAccount::Provider(account) => account
                .state
                .lock()
                .credential()
                .ok_or(crate::error::AppError::NoAccountError)?
                .account
                .dump(),
        }
    }
}

/// Proof that the api lock of [`Self::session`] is held: every login, the
/// login metadata read and anything else that spends or rotates the
/// account's one-time session token takes one, and reads the session from it
/// (so a guard of another account cannot be passed). It is made only by
/// [`AccountSession::lock_api`] (the api lock alone) and
/// [`LoginGuard::lock_api`] (under the login lock), so wherever both locks
/// are held the login lock was taken first, and the api guard, borrowing the
/// login guard, is released first.
pub struct ApiGuard<'a> {
    session: &'a AccountSession,
    _guard: tokio::sync::MutexGuard<'a, ()>,
}

impl<'a> ApiGuard<'a> {
    /// The account whose api lock this is.
    pub fn session(&self) -> &'a AccountSession {
        self.session
    }
}

/// The account's login lock (see [`AccountSession::lock_login`]). The api
/// lock is taken under it with [`Self::lock_api`].
pub struct LoginGuard<'a> {
    session: &'a AccountSession,
    _guard: tokio::sync::MutexGuard<'a, ()>,
}

impl LoginGuard<'_> {
    /// Take the api lock of the same account under this login lock: the
    /// one lock order (`login_lock`, then `api_lock`) wherever both are held.
    pub(super) async fn lock_api(&self) -> ApiGuard<'_> {
        self.session.lock_api().await
    }

    /// The account whose login lock this is.
    pub fn session(&self) -> &AccountSession {
        self.session
    }
}

#[cfg(test)]
mod tests {
    use super::super::account::{AccountType, SekaiAccount, SekaiAccountNuverse};
    use super::AccountSession;

    fn dummy_session() -> AccountSession {
        AccountSession::new(AccountType::Nuverse(SekaiAccountNuverse {
            user_id: "1".to_string(),
            device_id: String::new(),
            access_token: String::new(),
        }))
    }

    // try_reserve (used by lock-aware session routing) must reflect whether the
    // per-account api_lock is currently free, without holding it.
    #[tokio::test]
    async fn try_reserve_reflects_lock_state() {
        let session = dummy_session();
        assert!(session.try_reserve(), "free lock is reservable");
        let guard = session.lock_api().await;
        assert!(!session.try_reserve(), "held lock is not reservable");
        drop(guard);
        assert!(session.try_reserve(), "released lock is reservable again");
    }

    #[tokio::test]
    async fn session_exposes_account_token_and_independent_locks() {
        let session = dummy_session();
        assert_eq!(session.user_id(), "1");
        session.set_user_id("42".to_string());
        assert_eq!(session.user_id(), "42");

        assert_eq!(session.get_session_token(), None);
        session.set_session_token(Some("token".to_string()));
        assert_eq!(session.get_session_token().as_deref(), Some("token"));
        session.set_session_token(None);
        assert_eq!(session.get_session_token(), None);

        let login_guard = session.lock_login().await;
        assert!(
            session.try_reserve(),
            "the login lock leaves the api lock free"
        );
        let api_guard = login_guard.lock_api().await;
        assert!(!session.try_reserve());
        assert_eq!(api_guard.session().key(), session.key());
        assert_eq!(login_guard.session().key(), session.key());
        drop(api_guard);
        assert!(
            session.try_reserve(),
            "dropping the api guard frees the api lock"
        );
        drop(login_guard);

        assert_eq!(session.key(), session.clone().key());
        assert_ne!(session.key(), dummy_session().key());
        session.set_session_token(Some("token".to_string()));
        assert!(!session.needs_login());
        session.invalidate();
        assert!(session.needs_login());
        assert_eq!(session.get_session_token(), None);
        session.mark_logged_in(3);
        assert!(!session.needs_login());
        assert!(!session.needs_login_on(3));
        assert!(session.needs_login_on(4), "logged in on another route");

        // Why the pending login is owed.
        use crate::telemetry::ReloginTrigger;
        assert_eq!(
            session.pending_login_trigger(4),
            ReloginTrigger::EgressSwitch,
            "a login made on a route the region left"
        );
        session.invalidate_for_switch();
        assert!(session.needs_login_on(3));
        assert_eq!(session.get_session_token(), None);
        assert_eq!(
            session.pending_login_trigger(3),
            ReloginTrigger::EgressSwitch
        );
        session.mark_logged_in(3);
        session.invalidate();
        assert_eq!(session.pending_login_trigger(3), ReloginTrigger::FirstUse);
        session.invalidate_for_switch();
        session.invalidate();
        assert_eq!(
            session.pending_login_trigger(3),
            ReloginTrigger::FirstUse,
            "a later invalidation for another reason wins"
        );
        session.mark_logged_in(3);

        let dumped = session.dump_account().unwrap();
        let restored: serde_json::Value = rmp_serde::from_slice(&dumped).unwrap();
        assert_eq!(restored["userID"], 42);
    }

    // A reload recognises a session by the account it was loaded from, not
    // by what its logins changed since (a Nuverse login may move the user
    // id), and never matches a Provider session.
    #[test]
    fn sessions_are_matched_by_their_loaded_account() {
        let loaded = AccountType::Nuverse(SekaiAccountNuverse {
            user_id: "1".to_string(),
            device_id: String::new(),
            access_token: String::new(),
        });
        let session = dummy_session();
        assert!(session.loaded_from(&loaded));
        session.set_user_id("42".to_string());
        assert!(session.loaded_from(&loaded));
        let mut other = loaded.clone();
        other.set_user_id("42".to_string());
        assert!(!session.loaded_from(&other));
        assert!(!AccountSession::from_provider("key".to_string()).loaded_from(&loaded));
    }
}
