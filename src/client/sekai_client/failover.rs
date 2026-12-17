//! Egress failover: standby probes after route failures, the operator
//! switch, and the periodic failback to the primary route.

use std::sync::Arc;
use std::time::Duration;

use tracing::warn;

use crate::client::egress::{EgressStatus, Evaluation, FailureKind};
use crate::client::session::{AccountSession, ApiGuard};
use crate::error::AppError;
use crate::telemetry;

use super::{LoginResponse, SekaiClient};

impl SekaiClient {
    /// Log `session` in through each standby route of `evaluation`. The first
    /// one that accepts the login becomes the active route; otherwise the
    /// evaluation is handed back for the caller's verdict.
    pub(super) async fn probe_standbys<'a>(
        &self,
        api: &ApiGuard<'_>,
        evaluation: Evaluation<'a>,
        cause: &AppError,
    ) -> Result<LoginResponse, Evaluation<'a>> {
        let session = api.session();
        let region = self.region.as_str().to_uppercase();
        let from = self.egress.active_name().to_string();
        let mut found = None;
        for (index, route) in evaluation.standbys() {
            let probe = self.login_via(api, route, Some(EGRESS_PROBE_TIMEOUT)).await;
            telemetry::egress_probe(self.region, &route.name, "standby", probe.is_ok());
            match probe {
                Ok(login) => {
                    found = Some((*index, route.name.clone(), login));
                    break;
                }
                Err(e) => warn!(
                    "{} Egress probe through '{}' failed as well: {}",
                    region, route.name, e
                ),
            }
        }
        match found {
            Some((index, name, login)) => {
                evaluation.switch(
                    index,
                    format!("'{from}' failed ({cause}) while '{name}' logged in"),
                );
                session.mark_logged_in(self.egress.epoch());
                self.invalidate_sessions_except(Some(session));
                Ok(login)
            }
            None => Err(evaluation),
        }
    }

    /// A game call got no HTTP response on `epoch`'s route. When that keeps
    /// happening, see whether a standby route reaches the game.
    pub(super) async fn handle_route_failure(
        &self,
        session: &AccountSession,
        epoch: u64,
        error: &AppError,
    ) {
        if self.egress.len() < 2 {
            // Nowhere else to go: nothing to count, nothing to decide.
            return;
        }
        let Some(evaluation) = self.egress.note_failure(
            epoch,
            FailureKind::Call,
            session.key(),
            error,
            self.session_count(),
        ) else {
            return;
        };
        if evaluation.standbys().is_empty() {
            return;
        }
        let login_guard = session.lock_login().await;
        let api = login_guard.lock_api().await;
        if let Err(evaluation) = self.probe_standbys(&api, evaluation, error).await {
            evaluation.rest();
        }
    }

    /// The region's egress state (`GET /internal/egress`, `/health`).
    pub fn egress_status(&self) -> EgressStatus {
        self.egress.status()
    }

    /// Operator hold of the active egress route without a switch
    /// (`PUT /internal/egress` with only `hold`).
    pub fn hold_egress(&self, hold: bool) {
        self.egress.set_hold(hold);
    }

    /// Refresh the egress gate and route gauges (`/metrics`).
    pub fn publish_egress_metrics(&self) {
        self.egress.publish_metrics();
    }

    /// Operator switch to the named egress route (`PUT /internal/egress`).
    pub fn switch_egress(&self, name: &str, hold: Option<bool>) -> Result<(), AppError> {
        if self.egress.switch_to(name, hold)? {
            self.invalidate_sessions_except(None);
        }
        Ok(())
    }

    /// Periodic failback: when the region runs on a standby and the primary
    /// is due for a check, log one account in through the primary and return
    /// to it on success.
    pub async fn egress_tick(&self) {
        let Some((primary, evaluation)) = self.egress.failback_due() else {
            return;
        };
        let Some(session) = self.get_session() else {
            return;
        };
        // The probe rotates the session token, so keep serving calls off this
        // account until it is done. Lock order is login, then api, everywhere
        // both are held.
        let login_guard = session.lock_login().await;
        let api = login_guard.lock_api().await;
        let probe = self
            .login_via(&api, &primary, Some(EGRESS_PROBE_TIMEOUT))
            .await;
        telemetry::egress_probe(self.region, &primary.name, "failback", probe.is_ok());
        match probe {
            Ok(_) => {
                evaluation.switch(
                    0,
                    format!("primary '{}' accepts logins again", primary.name),
                );
                session.mark_logged_in(self.egress.epoch());
                self.invalidate_sessions_except(Some(&session));
            }
            Err(e) => evaluation.failback_failed(&e),
        }
    }

    /// Run `egress_tick` in the background. A no-op for a single-route region.
    pub fn start_egress_monitor(self: Arc<Self>) {
        if self.egress.len() < 2 {
            return;
        }
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(EGRESS_TICK_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                self.egress_tick().await;
            }
        });
    }
}

/// Per-route timeout of an egress probe login: a dead standby must not hold
/// the failing request for the full request timeout.
pub(super) const EGRESS_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// How often a region on a standby route checks whether failback is due.
pub(super) const EGRESS_TICK_INTERVAL: Duration = Duration::from_secs(30);
