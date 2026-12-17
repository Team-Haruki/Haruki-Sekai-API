//! Registry-driven master ingest (the `master_ingest` binary): reads the
//! registry's `current` and `blob/{sha256}` over HTTP (or, with
//! `ingest.source: local`, this node's master directories; `source.rs`) and
//! brings one or more database targets to that version, writing only changed
//! files. See `docs/master-registry-storage-and-ingest.md`, part B.
//!
//! Triggers: a reconcile of every region at startup and on
//! `ingest.reconcile_cron`, and of one region on the publish webhook (the
//! registry's, or an owner's `master_sync.notify`). A trigger never chooses
//! the data: every run reads the source's current manifest.

pub mod engine_version;
pub mod http;
pub mod registry_client;
pub mod run;
pub mod source;
pub mod target;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};
use tokio_cron_scheduler::{Job, JobScheduler};
use tracing::{error, info, warn};

use crate::config::{IngestConfig, IngestSourceKind, ServerRegion};
pub use registry_client::RegistryClient;
pub use run::TargetOutcome;
pub use source::{BlobSource, IngestSource, LocalDir, LocalSource, ManifestSource, NotSettled};
pub use target::Target;

/// Coalesces triggers of one region: a trigger during a run schedules
/// exactly one follow-up run.
#[derive(Default)]
struct RegionTrigger {
    running: AtomicBool,
    pending: AtomicBool,
}

/// Last outcome per (target, region), for `/health`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StatusEntry {
    pub at: String,
    #[serde(flatten)]
    pub outcome: TargetOutcome,
}

pub struct Ingester {
    pub config: IngestConfig,
    /// Where runs read master data from (`ingest.source`).
    pub source: IngestSource,
    pub targets: Vec<Arc<Target>>,
    regions: Vec<ServerRegion>,
    triggers: HashMap<ServerRegion, RegionTrigger>,
    /// Regions reconciled at once (`parse_concurrency`).
    slots: tokio::sync::Semaphore,
    status: parking_lot::Mutex<BTreeMap<String, BTreeMap<String, StatusEntry>>>,
}

/// Validate the section (names, cron, concurrency) before anything connects.
pub fn validate(config: &IngestConfig) -> Result<()> {
    if config.source == IngestSourceKind::Registry && config.registry_url.trim().is_empty() {
        bail!("ingest.registry_url is empty");
    }
    if config.targets.is_empty() {
        bail!("ingest.targets is empty");
    }
    if config.parse_concurrency == 0 {
        bail!("ingest.parse_concurrency must be at least 1");
    }
    let mut names = std::collections::HashSet::new();
    let mut databases: HashMap<String, &str> = HashMap::new();
    for t in &config.targets {
        let valid = !t.name.is_empty()
            && t.name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !valid {
            bail!("ingest target name {:?} must be [A-Za-z0-9_-]+", t.name);
        }
        if !names.insert(t.name.as_str()) {
            bail!("ingest target name {:?} is used twice", t.name);
        }
        if t.dsn.trim().is_empty() {
            bail!("ingest target {}: dsn is empty", t.name);
        }
        // Two targets on one database would share its typed tables and
        // `master_raw` while keeping separate state: they would undo each
        // other's writes.
        if let Some(other) = databases.insert(database_identity(&t.dsn), &t.name) {
            bail!(
                "ingest targets {other} and {} point at the same database",
                t.name
            );
        }
    }
    Ok(())
}

/// `host:port/dbname` of a PostgreSQL DSN, normalized (case of the host,
/// default port, loopback spellings, unix-socket `host=`/`port=`/`dbname=`
/// parameters); the trimmed DSN itself when it does not parse as a URL.
pub(crate) fn database_identity(dsn: &str) -> String {
    let dsn = dsn.trim();
    let Ok(url) = reqwest::Url::parse(dsn) else {
        return dsn.to_string();
    };
    let param = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    };
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .map(str::to_string)
        .or_else(|| param("host"))
        .unwrap_or_else(|| "localhost".into())
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    let host = match host.as_str() {
        "127.0.0.1" | "::1" => "localhost".to_string(),
        _ => host,
    };
    let port = url
        .port()
        .or_else(|| param("port").and_then(|p| p.parse().ok()))
        .unwrap_or(5432);
    let path_db = url.path().trim_start_matches('/');
    let dbname = if path_db.is_empty() {
        param("dbname").unwrap_or_else(|| url.username().to_string())
    } else {
        path_db.to_string()
    };
    format!("{host}:{port}/{dbname}")
}

impl Ingester {
    /// Load every target (schema, table lists) and connect lazily; reads the
    /// registry at `registry_url` (`ingest.source: local` needs the master
    /// directories: [`Ingester::open`] with [`IngestSource::from_config`]).
    pub async fn new(config: IngestConfig) -> Result<Self> {
        if config.source == IngestSourceKind::Local {
            bail!("ingest.source is local: open the ingester with its master directories");
        }
        let source = IngestSource::registry(&config);
        Self::open(config, source).await
    }

    /// Load every target (schema, table lists) and connect lazily, reading
    /// from `source`.
    pub async fn open(config: IngestConfig, source: IngestSource) -> Result<Self> {
        validate(&config)?;
        let pool_size_floor = (2 * config.parse_concurrency + 1) as u32;
        let mut targets = Vec::new();
        for cfg in &config.targets {
            let size = if cfg.max_connections < pool_size_floor {
                warn!(
                    "Ingest target {}: max_connections {} raised to {} (2 per concurrent region + 1)",
                    cfg.name, cfg.max_connections, pool_size_floor
                );
                pool_size_floor
            } else {
                cfg.max_connections
            };
            targets.push(Arc::new(Target::open(cfg.clone(), size).await?));
        }
        Ok(Self::with_source(config, targets, source))
    }

    /// Opened targets reading the registry at `registry_url`.
    pub fn with_targets(config: IngestConfig, targets: Vec<Arc<Target>>) -> Self {
        let source = IngestSource::registry(&config);
        Self::with_source(config, targets, source)
    }

    pub fn with_source(
        config: IngestConfig,
        targets: Vec<Arc<Target>>,
        source: IngestSource,
    ) -> Self {
        let mut regions: Vec<ServerRegion> = targets
            .iter()
            .flat_map(|t| t.cfg.regions.iter().copied())
            .collect();
        regions.sort();
        regions.dedup();
        let triggers = regions
            .iter()
            .map(|r| (*r, RegionTrigger::default()))
            .collect();
        Self {
            source,
            slots: tokio::sync::Semaphore::new(config.parse_concurrency.max(1)),
            config,
            targets,
            regions,
            triggers,
            status: parking_lot::Mutex::new(BTreeMap::new()),
        }
    }

    pub fn regions(&self) -> &[ServerRegion] {
        &self.regions
    }

    pub fn target(&self, name: &str) -> Option<&Arc<Target>> {
        self.targets.iter().find(|t| t.name == name)
    }

    /// Wait until the registry answers `/health` and refuse an fs registry
    /// (its `blob/` URLs die with every publish). A local source is checked
    /// by every run instead (a directory the producer has not created yet
    /// skips that region until it exists).
    pub async fn check_source(&self) -> Result<()> {
        let IngestSource::Registry(registry) = &self.source else {
            return Ok(());
        };
        let mut delay = std::time::Duration::from_secs(1);
        loop {
            match registry.blob_store().await {
                Ok(kind) if kind == "pg" => return Ok(()),
                Ok(kind) => bail!(
                    "registry {} runs blob_store {kind:?}; the ingester requires `registry.blob_store: pg`",
                    registry.base()
                ),
                Err(e) => {
                    warn!(
                        "Registry {} not reachable yet ({:#}); retrying in {:?}",
                        registry.base(),
                        e,
                        delay
                    );
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(std::time::Duration::from_secs(30));
                }
            }
        }
    }

    /// [`Ingester::check_source`], under its name from before local sources.
    pub async fn check_registry(&self) -> Result<()> {
        self.check_source().await
    }

    /// The registry client that was the `registry` field before local
    /// sources (now [`Ingester::source`]); `None` for `ingest.source: local`.
    #[deprecated(
        note = "use the `source` field (`IngestSource::Registry`); removed in the next major version"
    )]
    pub fn registry(&self) -> Option<&RegistryClient> {
        match &self.source {
            IngestSource::Registry(client) => Some(client),
            IngestSource::Local(_) => None,
        }
    }

    /// Reconcile one region now (all targets), waiting for a slot.
    pub async fn reconcile_region(&self, region: ServerRegion) -> Vec<(String, TargetOutcome)> {
        let _slot = self.slots.acquire().await;
        let started = std::time::Instant::now();
        let outcomes = run::reconcile_region(
            &self.source,
            &self.targets,
            region,
            self.config.stage_tables,
            self.config.stage_bytes,
        )
        .await;
        crate::telemetry::ingest_run_duration(region, started.elapsed());
        let at = chrono::Utc::now().to_rfc3339();
        let mut status = self.status.lock();
        for (target, outcome) in &outcomes {
            crate::telemetry::ingest_run(target, region, outcome.label());
            match outcome {
                TargetOutcome::Skipped { reason } => warn!(
                    "{} Target {} skipped: {}",
                    region.as_str().to_uppercase(),
                    target,
                    reason
                ),
                TargetOutcome::Waiting { reason } => info!(
                    "{} Target {} waiting: {}; retrying on the next trigger",
                    region.as_str().to_uppercase(),
                    target,
                    reason
                ),
                _ => {}
            }
            status.entry(target.clone()).or_default().insert(
                region.as_str().to_string(),
                StatusEntry {
                    at: at.clone(),
                    outcome: outcome.clone(),
                },
            );
        }
        outcomes
    }

    /// Schedule a reconcile of `region` in the background (coalesced).
    pub fn trigger(self: &Arc<Self>, region: ServerRegion) -> bool {
        let Some(trigger) = self.triggers.get(&region) else {
            return false;
        };
        trigger.pending.store(true, Ordering::SeqCst);
        if trigger.running.swap(true, Ordering::SeqCst) {
            return true;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let trigger = &this.triggers[&region];
            loop {
                trigger.pending.store(false, Ordering::SeqCst);
                this.reconcile_region(region).await;
                if trigger.pending.load(Ordering::SeqCst) {
                    continue;
                }
                trigger.running.store(false, Ordering::SeqCst);
                // A trigger that saw `running` just before it was cleared.
                if trigger.pending.load(Ordering::SeqCst)
                    && !trigger.running.swap(true, Ordering::SeqCst)
                {
                    continue;
                }
                break;
            }
        });
        true
    }

    pub fn trigger_all(self: &Arc<Self>) {
        for region in self.regions.clone() {
            self.trigger(region);
        }
    }

    /// Timer reconcile on `reconcile_cron` (empty disables it).
    pub async fn start_timer(self: &Arc<Self>) -> Result<Option<JobScheduler>> {
        let cron = self.config.reconcile_cron.trim().to_string();
        if cron.is_empty() {
            return Ok(None);
        }
        let scheduler = JobScheduler::new().await?;
        let this = self.clone();
        let job = Job::new_async(cron.as_str(), move |_uuid, _lock| {
            let this = this.clone();
            Box::pin(async move {
                this.trigger_all();
            })
        })?;
        scheduler.add(job).await?;
        scheduler.start().await?;
        info!("Ingest reconcile scheduled ({cron})");
        Ok(Some(scheduler))
    }

    pub fn status(&self) -> BTreeMap<String, BTreeMap<String, StatusEntry>> {
        self.status.lock().clone()
    }
}

/// Log a startup failure of the ingest role and exit non-zero.
pub fn fatal(e: &anyhow::Error) -> ! {
    error!("master_ingest: {e:#}");
    std::process::exit(1)
}
