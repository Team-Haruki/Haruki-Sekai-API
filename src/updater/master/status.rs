//! The observable state of a region's master producer: the last check, its
//! result and error, the per-version backoff. `/health` lists it under
//! `producers` (informational: it never changes `status`), and the metrics
//! carry the same facts (`docs/metrics.md`, "Master producer").

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::config::ServerRegion;
use crate::telemetry::MasterRunResult;

/// Where and how the last failed check failed. Both are closed sets (this
/// is served by the public `/health`; error texts carry URLs and paths and
/// stay in the log line next to it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProducerFailure {
    /// `version_file` (the version file could not be read), `version_check`
    /// (the login probe), `download` (download or decode), or the publish
    /// stage that failed (`exports`, `prune`, `version`; see
    /// `updater::publish::PublishStage`).
    pub step: &'static str,
    /// The error's kind (`AppError::kind`), absent when the step reports
    /// none (the version check logs its own error).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    /// Unix ms of the failure.
    pub at: u64,
}

/// A producer's state at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProducerSnapshot {
    /// Unix ms the last check finished (any result; a check skipped because
    /// one was still running does not count).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_check_at: Option<u64>,
    /// `ok`, `no_change`, `failed`, `backoff` or `maintenance`
    /// (`MasterRunResult`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_result: Option<&'static str>,
    /// Unix ms of the last check that ended `ok` or `no_change`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<u64>,
    /// The last failure, kept after later successes (compare `at` with
    /// `lastSuccessAt`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<ProducerFailure>,
    /// Checks that failed in a row (a held-back check and one that found
    /// the game under maintenance neither add nor reset; a success resets).
    pub consecutive_failures: u32,
    /// Unix ms until which the failing version is held back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backoff_until: Option<u64>,
    /// The data version this producer last published (in this process).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_version: Option<String>,
}

/// One check's outcome as the status records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckOutcome {
    pub result: MasterRunResult,
    /// `(step, kind)` of a failed check.
    pub failure: Option<(&'static str, Option<&'static str>)>,
    /// The data version a check published.
    pub published: Option<String>,
}

impl CheckOutcome {
    pub(crate) fn of(result: MasterRunResult) -> Self {
        Self {
            result,
            failure: None,
            published: None,
        }
    }

    pub(crate) fn failed(step: &'static str, kind: Option<&'static str>) -> Self {
        Self {
            result: MasterRunResult::Failed,
            failure: Some((step, kind)),
            published: None,
        }
    }
}

/// The live state of one region's producer, shared by the producer (writer)
/// and `/health` (reader).
#[derive(Debug, Default)]
pub struct ProducerStatus {
    snapshot: parking_lot::Mutex<ProducerSnapshot>,
}

fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

impl ProducerStatus {
    pub fn snapshot(&self) -> ProducerSnapshot {
        self.snapshot.lock().clone()
    }

    /// The last finished check's result, if any.
    pub fn last_result(&self) -> Option<&'static str> {
        self.snapshot.lock().last_result
    }

    /// Record a finished check; `retry_at` is when a held-back version is
    /// attempted again. Returns the new state.
    pub(crate) fn record(
        &self,
        outcome: &CheckOutcome,
        retry_at: Option<Instant>,
    ) -> ProducerSnapshot {
        let now = SystemTime::now();
        let now_ms = unix_ms(now);
        let mut snapshot = self.snapshot.lock();
        snapshot.last_check_at = Some(now_ms);
        snapshot.last_result = Some(outcome.result.as_str());
        match outcome.result {
            MasterRunResult::Ok | MasterRunResult::NoChange => {
                snapshot.last_success_at = Some(now_ms);
                snapshot.consecutive_failures = 0;
            }
            MasterRunResult::Failed => {
                snapshot.consecutive_failures = snapshot.consecutive_failures.saturating_add(1);
            }
            // Maintenance is the game's doing, not the producer's: it
            // neither extends nor ends a failure streak.
            MasterRunResult::Backoff | MasterRunResult::Maintenance => {}
        }
        if let Some((step, kind)) = outcome.failure {
            snapshot.last_error = Some(ProducerFailure {
                step,
                kind,
                at: now_ms,
            });
        }
        if let Some(version) = &outcome.published {
            snapshot.data_version = Some(version.clone());
        }
        snapshot.backoff_until =
            retry_at.map(|at| unix_ms(now + at.saturating_duration_since(Instant::now())));
        snapshot.clone()
    }
}

/// Every producer of this node by region, filled in when the scheduler
/// starts them (`AppState::producers`).
#[derive(Debug, Default)]
pub struct ProducerStatuses {
    regions: parking_lot::RwLock<HashMap<ServerRegion, Arc<ProducerStatus>>>,
}

impl ProducerStatuses {
    pub fn insert(&self, region: ServerRegion, status: Arc<ProducerStatus>) {
        self.regions.write().insert(region, status);
    }

    pub fn get(&self, region: ServerRegion) -> Option<Arc<ProducerStatus>> {
        self.regions.read().get(&region).cloned()
    }

    /// Every producer's state, keyed by region name.
    pub fn snapshot(&self) -> BTreeMap<&'static str, ProducerSnapshot> {
        self.regions
            .read()
            .iter()
            .map(|(region, status)| (region.as_str(), status.snapshot()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_results_failures_and_backoff() {
        let status = ProducerStatus::default();
        assert_eq!(status.snapshot(), ProducerSnapshot::default());
        assert_eq!(
            serde_json::to_value(status.snapshot()).unwrap(),
            serde_json::json!({"consecutiveFailures": 0})
        );

        let retry_at = Instant::now() + std::time::Duration::from_secs(60);
        let failed = status.record(
            &CheckOutcome::failed("download", Some("network_error")),
            Some(retry_at),
        );
        assert_eq!(failed.last_result, Some("failed"));
        assert_eq!(failed.consecutive_failures, 1);
        let error = failed.last_error.clone().unwrap();
        assert_eq!(
            (error.step, error.kind),
            ("download", Some("network_error"))
        );
        let until = failed.backoff_until.unwrap();
        assert!(until >= error.at + 59_000 && until <= error.at + 61_000);
        let json = serde_json::to_value(&failed).unwrap();
        assert_eq!(json["lastError"]["step"], "download");
        assert_eq!(json["lastError"]["kind"], "network_error");
        assert!(json.get("lastSuccessAt").is_none());

        // Held back: the count stays, the backoff too.
        let held = status.record(&CheckOutcome::of(MasterRunResult::Backoff), Some(retry_at));
        assert_eq!(held.consecutive_failures, 1);
        assert_eq!(held.last_result, Some("backoff"));
        let again = status.record(&CheckOutcome::failed("version_check", None), None);
        assert_eq!(again.consecutive_failures, 2);
        assert!(again.backoff_until.is_none());
        assert!(serde_json::to_value(&again).unwrap()["lastError"]
            .get("kind")
            .is_none());

        let ok = status.record(
            &CheckOutcome {
                published: Some("6.0.0.49".to_string()),
                ..CheckOutcome::of(MasterRunResult::Ok)
            },
            None,
        );
        assert_eq!(ok.consecutive_failures, 0);
        assert_eq!(ok.data_version.as_deref(), Some("6.0.0.49"));
        assert!(ok.last_success_at.is_some());
        assert_eq!(ok.last_error.unwrap().step, "version_check", "kept");
    }

    // Maintenance is recorded as its own result and leaves the failure
    // streak, the last error and the backoff as they were.
    #[test]
    fn maintenance_neither_adds_to_nor_resets_the_failure_streak() {
        let status = ProducerStatus::default();
        let maintenance = status.record(&CheckOutcome::of(MasterRunResult::Maintenance), None);
        assert_eq!(maintenance.last_result, Some("maintenance"));
        assert_eq!(maintenance.consecutive_failures, 0);
        assert!(maintenance.last_error.is_none() && maintenance.last_success_at.is_none());
        assert_eq!(status.last_result(), Some("maintenance"));

        status.record(
            &CheckOutcome::failed("download", Some("network_error")),
            None,
        );
        let retry_at = Instant::now() + std::time::Duration::from_secs(60);
        let failed = status.record(&CheckOutcome::failed("version_check", None), Some(retry_at));
        assert_eq!(failed.consecutive_failures, 2);
        for _ in 0..5 {
            let during = status.record(
                &CheckOutcome::of(MasterRunResult::Maintenance),
                Some(retry_at),
            );
            assert_eq!(during.consecutive_failures, 2);
            assert_eq!(during.last_error, failed.last_error);
            assert_eq!(during.backoff_until, failed.backoff_until);
            assert!(during.last_success_at.is_none());
        }
        // A real failure after maintenance still counts.
        let after = status.record(&CheckOutcome::failed("download", None), None);
        assert_eq!(after.consecutive_failures, 3);
        // Recovery resets.
        let ok = status.record(&CheckOutcome::of(MasterRunResult::NoChange), None);
        assert_eq!(ok.consecutive_failures, 0);
    }

    #[test]
    fn statuses_are_listed_by_region_name() {
        let statuses = ProducerStatuses::default();
        assert!(statuses.snapshot().is_empty());
        let jp = Arc::new(ProducerStatus::default());
        statuses.insert(ServerRegion::Jp, jp.clone());
        statuses.insert(ServerRegion::Cn, Arc::default());
        jp.record(&CheckOutcome::of(MasterRunResult::NoChange), None);
        let snapshot = statuses.snapshot();
        assert_eq!(snapshot.keys().copied().collect::<Vec<_>>(), ["cn", "jp"]);
        assert_eq!(snapshot["jp"].last_result, Some("no_change"));
        assert!(Arc::ptr_eq(&statuses.get(ServerRegion::Jp).unwrap(), &jp));
    }
}
