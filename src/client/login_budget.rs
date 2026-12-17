//! A region's login budget: a token bucket that rations relogins.
//!
//! The login gate (`client::egress`) stops logins once they fail, and the
//! futility rule once relogins stop curing calls. Neither stops logins that
//! *succeed* and are needed again right away: two nodes logging the same
//! accounts in turn (each login displaces the other node's session), or any
//! loop that relogins per request. On 2026-11-12 such a loop sent about five
//! logins a second and got an egress IP refused. The budget caps that rate
//! whatever the cause: a relogin takes one token, the bucket refills at a
//! fixed rate, and a relogin finding it empty fails at once (as one behind a
//! closed gate does) instead of reaching the game.
//!
//! What it rations: recovery relogins, logins before a session's first use
//! (an egress switch, a standby's first call) and the Provider first-use
//! login. What it never refuses: the logins of an account load (startup, an
//! account-set change), which the account set itself bounds; the egress
//! standby/failback probes, which their own schedule budgets and which leave
//! through other routes; and version-check logins (the producer's
//! every-minute check, `/internal/login-probe`), which their schedule bounds
//! to about one a minute per region and which serving relogins spending
//! every token as it refills must not starve.

use std::time::Instant;

use parking_lot::Mutex;
use tracing::warn;

use crate::config::{LoginRateConfig, ServerRegion, DEFAULT_LOGIN_BURST_MIN};

#[derive(Default)]
struct Bucket {
    /// `None` until first used: the bucket starts full, at the capacity of
    /// the account set it first sees.
    tokens: Option<f64>,
    refilled_at: Option<Instant>,
    /// The last take found the bucket empty (logged once per dry spell).
    dry: bool,
}

pub struct LoginBudget {
    region: ServerRegion,
    /// Configured size; 0 derives it from the account count.
    burst: u32,
    /// Tokens per second; 0 turns the budget off.
    rate: f64,
    bucket: Mutex<Bucket>,
}

impl LoginBudget {
    /// A budget for `config`. `per_minute: 0` turns it off, which is logged
    /// (once per region, at client construction) so a node running without
    /// the storm protection says so. Config loading refuses a negative or
    /// non-finite rate; here any such value still means off, never a panic.
    pub fn new(region: ServerRegion, config: &LoginRateConfig) -> Self {
        let rate = if config.per_minute > 0.0 && config.per_minute.is_finite() {
            config.per_minute / 60.0
        } else {
            0.0
        };
        if rate <= 0.0 {
            warn!(
                "{} Login budget off (login_rate.per_minute: {}): relogins are not rationed",
                region.as_str().to_uppercase(),
                config.per_minute
            );
        }
        Self {
            region,
            burst: config.burst,
            rate,
            bucket: Mutex::new(Bucket::default()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.rate > 0.0
    }

    /// The bucket size for a pool of `accounts`: the configured burst, else
    /// twice the account count (a full relogin round right after the
    /// startup logins, and one more), at least [`DEFAULT_LOGIN_BURST_MIN`].
    pub fn capacity(&self, accounts: usize) -> f64 {
        if self.burst > 0 {
            return f64::from(self.burst);
        }
        let derived = u32::try_from(accounts.saturating_mul(2)).unwrap_or(u32::MAX);
        f64::from(derived.max(DEFAULT_LOGIN_BURST_MIN))
    }

    /// Take one relogin from the budget of a pool of `accounts`. `false`:
    /// the bucket is empty, do not log in.
    pub fn try_take(&self, accounts: usize) -> bool {
        self.try_take_at(accounts, Instant::now())
    }

    fn try_take_at(&self, accounts: usize, now: Instant) -> bool {
        if !self.is_enabled() {
            return true;
        }
        let capacity = self.capacity(accounts);
        let mut bucket = self.bucket.lock();
        let tokens = match (bucket.tokens, bucket.refilled_at) {
            (Some(tokens), Some(at)) => {
                let elapsed = now.saturating_duration_since(at).as_secs_f64();
                (tokens + elapsed * self.rate).min(capacity)
            }
            _ => capacity,
        };
        bucket.refilled_at = Some(now);
        if tokens >= 1.0 {
            bucket.tokens = Some(tokens - 1.0);
            bucket.dry = false;
            return true;
        }
        bucket.tokens = Some(tokens);
        if !bucket.dry {
            bucket.dry = true;
            warn!(
                "{} Login budget spent ({} relogins, {:.1} per minute): relogins fail fast until it refills",
                self.region.as_str().to_uppercase(),
                capacity,
                self.rate * 60.0
            );
        }
        false
    }

    /// Tokens left for a pool of `accounts` (refilled to now), for tests
    /// and diagnostics. `None` when the budget is off.
    #[cfg(test)]
    pub fn available(&self, accounts: usize) -> Option<f64> {
        if !self.is_enabled() {
            return None;
        }
        let capacity = self.capacity(accounts);
        let bucket = self.bucket.lock();
        Some(match (bucket.tokens, bucket.refilled_at) {
            (Some(tokens), Some(at)) => {
                (tokens + at.elapsed().as_secs_f64() * self.rate).min(capacity)
            }
            _ => capacity,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn budget(burst: u32, per_minute: f64) -> LoginBudget {
        LoginBudget::new(ServerRegion::Cn, &LoginRateConfig { burst, per_minute })
    }

    #[test]
    fn the_default_budget_is_on_and_sized_by_the_account_set() {
        let default = LoginBudget::new(ServerRegion::Jp, &LoginRateConfig::default());
        assert!(default.is_enabled());
        assert_eq!(default.capacity(0), 10.0);
        assert_eq!(default.capacity(3), 10.0);
        assert_eq!(default.capacity(20), 40.0);
        assert_eq!(budget(4, 6.0).capacity(20), 4.0, "a burst wins");
    }

    // The 2026-11-12 loop: five logins a second. The bucket lets the burst
    // through, then one relogin per refill interval.
    #[test]
    fn a_burst_then_one_relogin_per_refill() {
        let budget = budget(3, 6.0);
        let start = Instant::now();
        let mut granted = 0;
        for step in 0..50u64 {
            // 50 attempts over 10 s (5 a second).
            if budget.try_take_at(2, start + Duration::from_millis(step * 200)) {
                granted += 1;
            }
        }
        // 3 at once, then one every 10 s: the refill reaches the 4th token
        // at about 10 s, just past the last attempt (9.8 s).
        assert_eq!(granted, 3);
        assert!(budget.try_take_at(2, start + Duration::from_millis(10_500)));
        assert!(!budget.try_take_at(2, start + Duration::from_secs(11)));
        assert!(budget.try_take_at(2, start + Duration::from_secs(21)));
    }

    #[test]
    fn the_bucket_refills_only_up_to_its_capacity() {
        let budget = budget(2, 60.0);
        let start = Instant::now();
        assert!(budget.try_take_at(1, start));
        assert!(budget.try_take_at(1, start));
        assert!(!budget.try_take_at(1, start));
        // An hour idle refills two tokens, not 3600.
        let later = start + Duration::from_secs(3600);
        assert!(budget.try_take_at(1, later));
        assert!(budget.try_take_at(1, later));
        assert!(!budget.try_take_at(1, later));
    }

    #[test]
    fn a_zero_or_invalid_rate_turns_the_budget_off() {
        for per_minute in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let budget = budget(1, per_minute);
            assert!(!budget.is_enabled(), "{per_minute}");
            assert!((0..100).all(|_| budget.try_take(1)));
            assert_eq!(budget.available(1), None);
        }
    }

    #[test]
    fn a_derived_bucket_grows_with_the_account_set() {
        let budget = budget(0, 6.0);
        let start = Instant::now();
        // First seen with 6 accounts: full at 12.
        for _ in 0..12 {
            assert!(budget.try_take_at(6, start));
        }
        assert!(!budget.try_take_at(6, start));
        // A larger set raises the ceiling, not the tokens left.
        assert!(!budget.try_take_at(30, start));
        assert!(budget.try_take_at(30, start + Duration::from_secs(11)));
    }
}
