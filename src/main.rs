use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use tracing::{error, info, warn};

use haruki_sekai_api::api::{create_internal_router, create_router};
use haruki_sekai_api::client::nuverse_schema::NuverseSchemaStore;
use haruki_sekai_api::client::SekaiClient;
use haruki_sekai_api::config::{Config, ServerRegion};
use haruki_sekai_api::db;
use haruki_sekai_api::error::AppError;
use haruki_sekai_api::updater;
use haruki_sekai_api::upstream::RegionRouter;
use sekai_http::server;

use haruki_sekai_api::AppState;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

type ClientInitTask = tokio::task::JoinHandle<Result<(ServerRegion, Arc<SekaiClient>), AppError>>;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Config is loaded before logging init so backend.log_level can seed the
    // default filter (RUST_LOG still wins); config errors go to stderr directly.
    let config = match Config::load() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("Failed to load config: {}", e);
            std::process::exit(1);
        }
    };
    sekai_http::logging::init(&config.backend.log_level);
    haruki_sekai_api::telemetry::install("haruki-sekai-api");

    info!(
        "========================= Haruki Sekai API v{} =========================",
        env!("CARGO_PKG_VERSION")
    );
    info!("Powered by Haruki Dev Team");
    info!(
        "{}",
        haruki_sekai_api::api::internal::auth_summary(&config.backend)
    );
    for entry in config.forwarding_to_standby() {
        warn!(
            "{} points at a node this node pushes the region's accounts to (account_sync.peers): \
             a standby refuses game calls from peers, so this entry can only fail",
            entry
        );
    }
    let state = match init_app_state(config).await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            error!("Failed to initialize application: {}", e);
            std::process::exit(1);
        }
    };
    let app = create_router(state.clone());
    let internal_app = create_internal_router(state.clone());
    let _scheduler = match updater::start_scheduler(
        &state.clients,
        &state.config,
        state.master_db.clone(),
        &state.version_locks,
        &state.syncers,
    )
    .await
    {
        Ok(s) => Some(s),
        Err(e) => {
            error!("Failed to start scheduler: {}", e);
            None
        }
    };
    let addr: SocketAddr = format!(
        "{}:{}",
        state.config.backend.host, state.config.backend.port
    )
    .parse()
    .expect("Invalid address");
    info!("Starting HTTP server at {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let mut servers = vec![(listener, app)];
    if let (Some(internal_app), Some(listen)) =
        (internal_app, state.config.backend.internal_listen())
    {
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to bind backend.internal_listen {listen}: {e}"))?;
        info!(
            "Starting internal HTTP server at {} (/internal/* and /metrics are served only here)",
            listener.local_addr()?
        );
        servers.push((listener, internal_app));
    }
    server::serve_all(servers, server::shutdown_signal()).await;
    info!("Server shutdown complete");
    Ok(())
}

async fn init_app_state(config: Config) -> anyhow::Result<AppState> {
    let jp_cookie_url = nonempty_string(&config.jp_sekai_cookie_url);
    let proxy_opt = nonempty_string(&config.proxy);
    let http_client = SekaiClient::build_http_client(proxy_opt.as_deref())?;
    let schema_cache = load_schema_cache(&config);
    let clients = initialize_clients(
        &config,
        proxy_opt.clone(),
        jp_cookie_url,
        http_client,
        &schema_cache,
    )
    .await;
    let routers = build_routers(&config, &clients)?;
    haruki_sekai_api::updater::account_sync::start(&config, &clients)?;
    // Fails only on the users database (fail-closed: never open mode) or an
    // empty master DSN; Redis and the master database may come up later.
    let db::Dependencies {
        db,
        redis,
        master_db,
        master_db_pending,
    } = db::connect_dependencies(&config).await?;
    let jwt_secret = nonempty_string(&config.backend.sekai_user_jwt_signing_key);
    let version_locks: HashMap<_, _> = config
        .servers
        .keys()
        .map(|region| (*region, Arc::new(tokio::sync::Mutex::new(()))))
        .collect();
    let syncers = haruki_sekai_api::updater::sync::build_syncers(
        &config,
        &clients,
        master_db.clone(),
        &version_locks,
    );
    Ok(AppState {
        config,
        clients,
        routers,
        syncers,
        version_locks,
        db,
        master_db,
        master_db_pending,
        redis,
        jwt_secret,
        coalescer: Arc::new(haruki_sekai_api::RequestCoalescer::default()),
    })
}

fn nonempty_string(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_string())
}

fn load_schema_cache(config: &Config) -> HashMap<String, Arc<NuverseSchemaStore>> {
    let mut schema_cache: HashMap<String, Arc<NuverseSchemaStore>> = HashMap::new();
    for (region, server_config) in &config.servers {
        let path = &server_config.nuverse_schema_bundle_path;
        if server_config.enabled
            && !region.is_cp_server()
            && !path.is_empty()
            && !schema_cache.contains_key(path)
        {
            match SekaiClient::load_nuverse_schema_store(path) {
                Ok(store) => {
                    schema_cache.insert(path.clone(), Arc::new(store));
                }
                Err(e) => error!("Failed to load Nuverse schema bundle {}: {}", path, e),
            }
        }
    }
    schema_cache
}

async fn initialize_clients(
    config: &Config,
    proxy: Option<String>,
    jp_cookie_url: Option<String>,
    http_client: reqwest::Client,
    schema_cache: &HashMap<String, Arc<NuverseSchemaStore>>,
) -> HashMap<ServerRegion, Arc<SekaiClient>> {
    let mut init_tasks = Vec::new();
    for (region, server_config) in &config.servers {
        if server_config.enabled {
            let region = *region;
            let server_config = server_config.clone();
            let proxy = proxy.clone();
            let jp_cookie_url = jp_cookie_url.clone();
            let http_client = http_client.clone();
            let needs_store =
                !region.is_cp_server() && !server_config.nuverse_schema_bundle_path.is_empty();
            let nuverse_store = if needs_store {
                schema_cache
                    .get(&server_config.nuverse_schema_bundle_path)
                    .cloned()
            } else {
                None
            };

            init_tasks.push(tokio::spawn(async move {
                info!("Initializing {} server...", region.as_str().to_uppercase());
                if needs_store && nuverse_store.is_none() {
                    return Err(AppError::IoError(format!(
                        "Nuverse schema bundle not loaded for {}",
                        region.as_str()
                    )));
                }
                let client = SekaiClient::new(
                    region,
                    server_config,
                    proxy,
                    jp_cookie_url,
                    http_client,
                    nuverse_store,
                )
                .await?;
                client.init().await?;
                Ok::<_, AppError>((region, Arc::new(client)))
            }));
        }
    }
    collect_initialized_clients(init_tasks).await
}

async fn collect_initialized_clients(
    init_tasks: Vec<ClientInitTask>,
) -> HashMap<ServerRegion, Arc<SekaiClient>> {
    let mut clients = HashMap::new();
    let results = futures::future::join_all(init_tasks).await;
    for result in results {
        match result {
            Ok(Ok((region, client))) => {
                if let Err(e) = client.clone().start_account_updates() {
                    warn!(
                        "Failed to start account updates for {}: {}",
                        region.as_str(),
                        e
                    );
                }
                client.clone().start_egress_monitor();
                clients.insert(region, client);
            }
            Ok(Err(e)) => {
                error!("Failed to initialize server: {}", e);
            }
            Err(e) => {
                error!("Task panicked: {}", e);
            }
        }
    }
    clients
}

fn build_routers(
    config: &Config,
    clients: &HashMap<ServerRegion, Arc<SekaiClient>>,
) -> Result<HashMap<ServerRegion, Arc<RegionRouter>>, AppError> {
    let internal_http = haruki_sekai_api::upstream::build_internal_http_client()?;
    let mut routers = HashMap::new();
    for (region, server_config) in &config.servers {
        let local = clients
            .get(region)
            .cloned()
            .map(|c| (c, server_config.local_priority));
        if let Some(router) = haruki_sekai_api::upstream::RegionRouter::new(
            *region,
            local,
            &server_config.upstreams,
            internal_http.clone(),
        ) {
            routers.insert(*region, Arc::new(router));
        }
    }
    Ok(routers)
}
