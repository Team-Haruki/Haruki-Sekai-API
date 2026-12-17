//! Registry-driven master ingest. Reuses the SekaiAPI config file (or a
//! minimal one with `backend: {}`): the `ingest` section selects the source
//! and the database targets. Reads only the registry's HTTP surface, or with
//! `ingest.source: local` this node's master directories
//! (`servers.<region>.master_dir`); see
//! `docs/master-registry-storage-and-ingest.md`, part B.

use std::net::SocketAddr;
use std::sync::Arc;

use tracing::{info, warn};

use haruki_sekai_api::config::{Config, Program};
use haruki_sekai_api::ingest::{self, IngestSource, Ingester};
use sekai_http::server;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let file = Config::load_file(Program::Ingest)?;
    sekai_http::logging::init(&file.config.backend.log_level);
    haruki_sekai_api::telemetry::install("master_ingest");
    info!(
        "Haruki Master Ingest v{} starting",
        env!("CARGO_PKG_VERSION")
    );
    file.startup_check(Program::Ingest)?;
    let config = file.config;
    if let Some(warning) = config.backend.internal_listen_ignored("master_ingest") {
        warn!("{}", warning);
    }
    let Some(ingest_config) = config.ingest.clone() else {
        anyhow::bail!("the config has no `ingest` section");
    };
    if config.master_database.enabled
        && ingest_config
            .targets
            .iter()
            .any(|t| t.dsn == config.master_database.dsn)
    {
        warn!(
            "master_database (the in-sync ingest) points at an ingest target: disable one of the two \
             so a database is not written by both"
        );
    }
    let source = match IngestSource::from_config(&config, &ingest_config) {
        Ok(source) => source,
        Err(e) => ingest::fatal(&e),
    };
    info!("Ingest source: {}", source.describe());
    let ingester = match Ingester::open(ingest_config, source).await {
        Ok(i) => Arc::new(i),
        Err(e) => ingest::fatal(&e),
    };
    for target in &ingester.targets {
        info!(
            "Ingest target {}: regions {:?}, raw {}, create_tables {}",
            target.name,
            target
                .cfg
                .regions
                .iter()
                .map(|r| r.as_str())
                .collect::<Vec<_>>(),
            target.cfg.raw,
            target.cfg.create_tables
        );
    }
    if let Err(e) = ingester.check_source().await {
        ingest::fatal(&e);
    }
    ingester.trigger_all();
    let _scheduler = ingester.start_timer().await?;

    let addr: SocketAddr = ingester.config.listen.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("Ingest listening on {}", addr);
    let metrics_tokens = haruki_sekai_api::telemetry::metrics_tokens(
        &config.backend,
        &ingester.config.webhook_token,
    );
    let app = ingest::http::router_with_metrics_tokens(ingester, metrics_tokens);
    server::serve(listener, app, server::shutdown_signal()).await;
    Ok(())
}
