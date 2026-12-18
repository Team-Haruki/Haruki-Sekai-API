//! Per-version failure backoff of one region's producer.

use std::time::{Duration, Instant};

use crate::client::LoginResponse;

/// Wait after the first failed production of a version; it doubles with
/// every further failure of the same version up to
/// [`VERSION_FAILURE_BACKOFF_MAX`]. The version check itself still runs on
/// every tick: only the download/decode/save of that version (and the asset
/// updater calls it triggers) is held back.
const VERSION_FAILURE_BACKOFF_MIN: Duration = Duration::from_secs(60);
const VERSION_FAILURE_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
/// Cron ticks drift by a little; a retry due within this much of a tick
/// runs on that tick rather than the next one.
const VERSION_FAILURE_BACKOFF_SLACK: Duration = Duration::from_secs(5);

/// The version a login reported, as far as production goes: a failure is
/// remembered against this, and any change starts afresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VersionKey {
    pub(super) data_version: String,
    pub(super) asset_version: String,
    pub(super) asset_hash: String,
    pub(super) cdn_version: i32,
}

impl VersionKey {
    pub(super) fn of(login: &LoginResponse) -> Self {
        Self {
            data_version: login.data_version.clone(),
            asset_version: login.asset_version.clone(),
            asset_hash: login.asset_hash.clone(),
            cdn_version: login.cdn_version,
        }
    }
}

/// Per-version failure backoff of one region's producer. Without it a
/// version whose production keeps failing (a payload that does not decode, a
/// CDN blob that is not there yet) is downloaded and decoded every minute
/// (about 358 MB for CN), holding the process-wide decode permit and calling
/// the asset updaters again each time.
#[derive(Debug, Default)]
pub(super) struct VersionBackoff {
    pub(super) state: Option<VersionFailures>,
}

#[derive(Debug)]
pub(super) struct VersionFailures {
    key: VersionKey,
    pub(super) failures: u32,
    retry_at: Instant,
}

impl VersionBackoff {
    /// `Some((failures, wait))` while production of `key` is held back.
    /// Another version forgets the failures of the previous one.
    pub(super) fn holds(&mut self, key: &VersionKey, now: Instant) -> Option<(u32, Duration)> {
        let state = self.state.as_ref()?;
        if &state.key != key {
            self.state = None;
            return None;
        }
        let due = state.retry_at.checked_sub(VERSION_FAILURE_BACKOFF_SLACK)?;
        (now < due).then(|| (state.failures, state.retry_at - now))
    }

    /// Production of `key`, started at `started`, failed. Returns the wait
    /// before the next attempt.
    pub(super) fn failed(&mut self, key: &VersionKey, started: Instant) -> Duration {
        let failures = match &self.state {
            Some(state) if &state.key == key => state.failures.saturating_add(1),
            _ => 1,
        };
        let wait = VERSION_FAILURE_BACKOFF_MIN
            .saturating_mul(1u32 << (failures - 1).min(16))
            .min(VERSION_FAILURE_BACKOFF_MAX);
        self.state = Some(VersionFailures {
            key: key.clone(),
            failures,
            retry_at: started + wait,
        });
        wait
    }

    pub(super) fn succeeded(&mut self) {
        self.state = None;
    }

    /// When the version held back is attempted again, while that is still
    /// ahead of `now` (for `/health` and the metrics).
    pub(super) fn retry_at(&self, now: Instant) -> Option<Instant> {
        self.state
            .as_ref()
            .map(|state| state.retry_at)
            .filter(|at| *at > now)
    }

    #[cfg(test)]
    pub(super) fn expire(&mut self) {
        if let Some(state) = &mut self.state {
            state.retry_at = Instant::now();
        }
    }
}
