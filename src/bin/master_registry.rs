//! Master data manager. Reuses the SekaiAPI config file: every region with a
//! `master_dir` is managed; regions with `master_sync.source_url` are pulled
//! from that owner node; `git` and `master_database` drive push and ingest;
//! the `registry` section configures the HTTP surface and subscribers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use tracing::{info, warn};

use haruki_sekai_api::config::{Config, Program};
use haruki_sekai_api::db;
use haruki_sekai_api::registry::blobs::open_blob_store;
use haruki_sekai_api::registry::state::RegistryState;
use haruki_sekai_api::registry::{http, Registry};
use haruki_sekai_api::updater::sync::build_syncers;
use sekai_http::server;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let file = Config::load_file(Program::Registry)?;
    sekai_http::logging::init(&file.config.backend.log_level);
    haruki_sekai_api::telemetry::install("master_registry");
    info!(
        "Haruki Master Registry v{} starting",
        env!("CARGO_PKG_VERSION")
    );
    file.startup_check(Program::Registry)?;
    let config = file.config;
    if let Some(warning) = config.backend.internal_listen_ignored("master_registry") {
        warn!("{}", warning);
    }

    // A master database that is down at startup is not fatal: the pool
    // reconnects on use and a failed in-sync ingest is retried.
    let (master_db, _) = db::connect_master_db(&config.master_database).await?;
    let version_states: HashMap<_, _> = config
        .servers
        .iter()
        .map(|(region, server)| {
            (
                *region,
                Arc::new(haruki_sekai_api::client::VersionState::for_server(
                    *region, server,
                )),
            )
        })
        .collect();
    let syncers = build_syncers(&config, &HashMap::new(), master_db, &version_states);
    let mut state = if config.registry.state_dsn.trim().is_empty() {
        info!("Registry state: files under {}", config.registry.state_dir);
        RegistryState::new(&config.registry.state_dir)
    } else {
        let state = RegistryState::connect_with_pool(
            &config.registry.state_dir,
            &config.registry.state_dsn,
            db::registry_state_pool_size(config.registry.blob_store),
        )
        .await?;
        info!("Registry state: database (registry.state_dsn)");
        state
    };
    let blobs = open_blob_store(&config.registry, &mut state).await?;
    info!("Registry blob store: {:?}", config.registry.blob_store);
    let config = Arc::new(config);
    let registry =
        Arc::new(Registry::with_state(config.clone(), syncers, state).with_blob_store(blobs));
    for region in registry.regions() {
        info!(
            "{} managed (owner: {})",
            region.as_str().to_uppercase(),
            if registry.syncers.contains_key(&region) {
                config.servers[&region].master_sync.source_url.as_str()
            } else {
                "<none, local files only>"
            }
        );
    }
    registry.publish_missing().await;
    // Blobs of existing manifests (first start on `blob_store: pg`): in the
    // background, reads fall back to the master directories meanwhile.
    tokio::spawn({
        let registry = registry.clone();
        async move {
            registry.import_blobs().await;
        }
    });
    let _scheduler = registry.start_polls().await?;

    let addr: SocketAddr = format!("{}:{}", config.registry.host, config.registry.port).parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("Registry listening on {}", addr);
    let app = http::router(registry);
    server::serve(listener, app, server::shutdown_signal()).await;
    Ok(())
}
