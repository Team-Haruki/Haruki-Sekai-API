use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use tracing::{error, info, warn};

use haruki_sekai_api::api::{create_internal_router, create_router};
use haruki_sekai_api::client::protocol;
use haruki_sekai_api::client::{RegionSchema, SekaiClient, VersionState};
use haruki_sekai_api::config::{Config, Program, ServerRegion};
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
    let file = match Config::load_file(Program::Api) {
        Ok(file) => file,
        Err(e) => {
            eprintln!("Failed to load config: {}", e);
            std::process::exit(1);
        }
    };
    sekai_http::logging::init(&file.config.backend.log_level);
    haruki_sekai_api::telemetry::install("haruki-sekai-api");

    info!(
        "========================= Haruki Sekai API v{} =========================",
        env!("CARGO_PKG_VERSION")
    );
    info!("Powered by Haruki Dev Team");
    // Unknown keys, region roles and config problems (a master forwarding
    // to its own standby among them); with strict_config a problem stops
    // the start here, before any login.
    if let Err(e) = file.startup_check(Program::Api) {
        error!("{:#}", e);
        std::process::exit(1);
    }
    let config = file.config;
    info!(
        "{}",
        haruki_sekai_api::api::internal::auth_summary(&config.backend)
    );
    // An auth scheme that is enabled but cannot work stops the start
    // (strict_config or not), before any login: it must never quietly run
    // the public API open.
    let auth_settings = match config.auth_settings() {
        Ok(settings) => settings,
        Err(problems) => {
            for problem in &problems {
                error!("Auth config problem: {}", problem);
            }
            error!(
                "{} auth config problem(s): haruki-sekai-api does not start (docs/auth.md)",
                problems.len()
            );
            std::process::exit(1);
        }
    };
    if auth_settings.is_open() {
        warn!("==================================================================");
        warn!("{}", auth_settings.describe());
        warn!(
            "Enable auth.simple_jwt (users database + backend.sekai_user_jwt_signing_key) or \
             auth.hydra before exposing this node; /health reports auth.mode \"open\""
        );
        warn!("==================================================================");
    } else {
        info!("{}", auth_settings.describe());
    }
    // Both listen addresses are checked and bound before anything logs in:
    // a value the node cannot listen on (a typo, a taken port, a tailnet IP
    // that is not up yet) must fail the start before the login round, or a
    // restart policy repeats that round on every restart. The sockets only
    // listen once startup is done, so callers are refused, not queued, in
    // between (as before).
    let (public, internal) = match reserve_listeners(&config) {
        Ok(reserved) => reserved,
        Err(e) => {
            error!("{:#}", e);
            std::process::exit(1);
        }
    };
    let state = match init_app_state(config, &auth_settings).await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            error!("Failed to initialize application: {}", e);
            std::process::exit(1);
        }
    };
    let app = create_router(state.clone());
    let internal_app = create_internal_router(state.clone());
    let _scheduler = match updater::start_scheduler_with_producers(
        &state.clients,
        &state.config,
        state.master_db.clone(),
        &state.version_states,
        &state.syncers,
        &state.producers,
    )
    .await
    {
        Ok(s) => Some(s),
        Err(e) => {
            error!("Failed to start scheduler: {}", e);
            None
        }
    };
    info!("Starting HTTP server at {}", public.addr);
    let listener = public.socket.listen()?;
    let mut servers = vec![(listener, app)];
    if let (Some(internal_app), Some(internal)) = (internal_app, internal) {
        let listener = internal.socket.listen().map_err(|e| {
            anyhow::anyhow!(
                "Failed to listen on backend.internal_listen {}: {e}",
                internal.addr
            )
        })?;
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

/// A listen address bound early (`server::reserve`), with the configured
/// address for the startup log.
struct Reserved {
    addr: SocketAddr,
    socket: server::ReservedAddr,
}

/// The public listener and, with `backend.internal_listen`, the internal one,
/// bound but not listening yet.
fn reserve_listeners(config: &Config) -> anyhow::Result<(Reserved, Option<Reserved>)> {
    let (public, internal) = config.backend.listen_addrs()?;
    let reserve = |addr: SocketAddr, key: &str| {
        server::reserve(addr)
            .map(|socket| Reserved { addr, socket })
            .map_err(|e| anyhow::anyhow!("Failed to bind {key} {addr}: {e}"))
    };
    let public = reserve(public, "backend.host/port")?;
    let internal = internal
        .map(|addr| reserve(addr, "backend.internal_listen"))
        .transpose()?;
    Ok((public, internal))
}

async fn init_app_state(
    config: Config,
    auth_settings: &haruki_sekai_api::config::AuthSettings,
) -> anyhow::Result<AppState> {
    let jp_cookie_url = nonempty_string(&config.jp_sekai_cookie_url);
    let proxy_opt = nonempty_string(&config.proxy);
    let http_client = SekaiClient::build_http_client(proxy_opt.as_deref())?;
    let schemas = load_region_schemas(&config);
    let clients = initialize_clients(
        &config,
        proxy_opt.clone(),
        jp_cookie_url,
        http_client,
        &schemas,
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
    let auth =
        haruki_sekai_api::auth::Auth::from_settings(auth_settings, db.as_ref(), &redis).await?;
    // One version identity per region: a served region's is its client's.
    let version_states: HashMap<_, _> = config
        .servers
        .iter()
        .map(|(region, server)| {
            let state = match clients.get(region) {
                Some(client) => client.version_state().clone(),
                None => Arc::new(VersionState::for_server(*region, server)),
            };
            (*region, state)
        })
        .collect();
    let syncers = haruki_sekai_api::updater::sync::build_syncers(
        &config,
        &clients,
        master_db.clone(),
        &version_states,
    );
    Ok(AppState {
        config,
        clients,
        routers,
        syncers,
        producers: Default::default(),
        version_states,
        db,
        master_db,
        master_db_pending,
        redis,
        jwt_secret,
        auth: Arc::new(auth),
        coalescer: Arc::new(haruki_sekai_api::RequestCoalescer::default()),
    })
}

fn nonempty_string(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_string())
}

/// Each enabled Nuverse region's schema bundle (`RegionSchema::open`: a
/// fixed file, or a set chosen by version from a bundles directory). A region
/// whose bundle cannot be loaded is left out and fails its client start.
fn load_region_schemas(config: &Config) -> HashMap<ServerRegion, Arc<RegionSchema>> {
    let mut schemas = HashMap::new();
    for (region, server_config) in &config.servers {
        if !server_config.enabled {
            continue;
        }
        match RegionSchema::open(*region, server_config) {
            Ok(Some(schema)) => {
                schemas.insert(*region, schema);
            }
            Ok(None) => {}
            Err(e) => error!(
                "Failed to load Nuverse schema bundle {}: {}",
                schema_source(server_config),
                e
            ),
        }
    }
    schemas
}

/// The configured bundle source, for a log line.
fn schema_source(server_config: &haruki_sekai_api::config::ServerConfig) -> &str {
    if server_config.nuverse_schema_bundles_dir.is_empty() {
        &server_config.nuverse_schema_bundle_path
    } else {
        &server_config.nuverse_schema_bundles_dir
    }
}

async fn initialize_clients(
    config: &Config,
    proxy: Option<String>,
    jp_cookie_url: Option<String>,
    http_client: reqwest::Client,
    schemas: &HashMap<ServerRegion, Arc<RegionSchema>>,
) -> HashMap<ServerRegion, Arc<SekaiClient>> {
    let mut init_tasks = Vec::new();
    for (region, server_config) in &config.servers {
        if server_config.enabled {
            let region = *region;
            let server_config = server_config.clone();
            let proxy = proxy.clone();
            let jp_cookie_url = jp_cookie_url.clone();
            let http_client = http_client.clone();
            let needs_store = protocol::for_region(region).uses_schema_bundle()
                && !(server_config.nuverse_schema_bundle_path.is_empty()
                    && server_config.nuverse_schema_bundles_dir.is_empty());
            let nuverse_store = if needs_store {
                schemas.get(&region).cloned()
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
