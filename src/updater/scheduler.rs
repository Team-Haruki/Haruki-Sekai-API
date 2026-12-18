use std::collections::HashMap;
use std::sync::Arc;

use sea_orm::DatabaseConnection;
use tokio_cron_scheduler::{Job, JobScheduler, JobSchedulerError};
use tracing::{error, info, warn};

use super::master::{LocalAccounts, MasterUpdater, ProducerStatuses, RemoteMasterSource};
use super::sync::MasterSyncer;
use crate::client::{RegionContext, SekaiClient, VersionState};
use crate::config::{Config, ServerRegion};

/// UTC, every 8 h at half past (01:30, 09:30, 17:30). The previous `0 0 */20 * * *`
/// fired at 00:00 and 20:00 (a 20 h then 4 h gap), on the full hour when upstream
/// connections are busiest.
const DEFAULT_COOKIE_REFRESH_CRON: &str = "0 30 1,9,17 * * *";

type ClientMap = HashMap<ServerRegion, Arc<SekaiClient>>;
type VersionStates = HashMap<ServerRegion, Arc<VersionState>>;
type SyncerMap = HashMap<ServerRegion, Arc<MasterSyncer>>;

/// Start every cron job. `version_states` must be the instances `AppState`
/// and the syncers hold (a served region's is its client's), so a remote-
/// account producer writes its region's version file through the same state.
pub async fn start_scheduler(
    clients: &ClientMap,
    config: &Config,
    db: Option<DatabaseConnection>,
    version_states: &VersionStates,
    syncers: &SyncerMap,
) -> Result<JobScheduler, JobSchedulerError> {
    let producers = ProducerStatuses::default();
    start_scheduler_with_producers(clients, config, db, version_states, syncers, &producers).await
}

/// [`start_scheduler`], registering every master producer it starts in
/// `producers` (`AppState::producers`, which `/health` lists).
pub async fn start_scheduler_with_producers(
    clients: &ClientMap,
    config: &Config,
    db: Option<DatabaseConnection>,
    version_states: &VersionStates,
    syncers: &SyncerMap,
    producers: &ProducerStatuses,
) -> Result<JobScheduler, JobSchedulerError> {
    let scheduler = JobScheduler::new().await?;
    let proxy = (!config.proxy.is_empty()).then(|| config.proxy.clone());
    schedule_cookie_refreshes(&scheduler, clients).await;
    schedule_local_master_updates(&scheduler, clients, config, db.clone(), &proxy, producers).await;
    for setting in config.deprecated_app_hash_settings() {
        warn!(
            "{} is deprecated and ignored: the polling AppHash updater was removed; push app \
identity to POST /internal/app-identity instead",
            setting
        );
    }
    schedule_remote_master_updates(
        &scheduler,
        clients,
        config,
        db,
        version_states,
        &proxy,
        producers,
    )
    .await;
    schedule_master_syncs(&scheduler, config, syncers).await;
    scheduler.start().await?;
    info!("Scheduler started");
    Ok(scheduler)
}

async fn add_job(
    scheduler: &JobScheduler,
    region: ServerRegion,
    cron: &str,
    label: &str,
    job: Result<Job, JobSchedulerError>,
) {
    let region = region.as_str().to_uppercase();
    match job {
        Ok(job) => {
            if let Err(e) = scheduler.add(job).await {
                error!("{} Failed to add {} job: {}", region, label, e);
            }
        }
        Err(e) => error!("{} Invalid cron expression '{}': {}", region, cron, e),
    }
}

async fn schedule_cookie_refreshes(scheduler: &JobScheduler, clients: &ClientMap) {
    for (region, client) in clients {
        if !client.refreshes_cookies() {
            continue;
        }
        let region_name = region.as_str().to_uppercase();
        let client = client.clone();
        info!(
            "{} Cookie refresh scheduled: {}",
            region_name, DEFAULT_COOKIE_REFRESH_CRON
        );
        let job = Job::new_async(DEFAULT_COOKIE_REFRESH_CRON, move |_uuid, _lock| {
            let client = client.clone();
            let region = region_name.clone();
            Box::pin(async move {
                info!("{} Running scheduled cookie refresh...", region);
                match client.refresh_cookies().await {
                    Ok(()) => info!("{} Cookies refreshed successfully", region),
                    Err(e) => error!("{} Failed to refresh cookies: {}", region, e),
                }
            })
        });
        add_job(
            scheduler,
            *region,
            DEFAULT_COOKIE_REFRESH_CRON,
            "cookie refresh",
            job,
        )
        .await;
    }
}

async fn schedule_local_master_updates(
    scheduler: &JobScheduler,
    clients: &ClientMap,
    config: &Config,
    db: Option<DatabaseConnection>,
    proxy: &Option<String>,
    producers: &ProducerStatuses,
) {
    for (region, client) in clients {
        let server = client.config();
        if !server.enable_master_updater || server.master_updater_cron.is_empty() {
            continue;
        }
        let cron = server.master_updater_cron.clone();
        let updater = Arc::new(MasterUpdater::new(
            client.context().clone(),
            Box::new(LocalAccounts::new(client.clone())),
            config.git.enabled.then_some(&config.git),
            proxy.clone(),
            config.asset_updater_servers.clone(),
            db.clone(),
            config.master_database.ingest_concurrency,
        ));
        producers.insert(*region, updater.status().clone());
        info!(
            "{} Master updater scheduled: {}",
            region.as_str().to_uppercase(),
            cron
        );
        let job = Job::new_async(cron.as_str(), move |_uuid, _lock| {
            let updater = updater.clone();
            Box::pin(async move { updater.check_update().await })
        });
        add_job(scheduler, *region, &cron, "master updater", job).await;
    }
}

async fn schedule_remote_master_updates(
    scheduler: &JobScheduler,
    clients: &ClientMap,
    config: &Config,
    db: Option<DatabaseConnection>,
    version_states: &VersionStates,
    proxy: &Option<String>,
    producers: &ProducerStatuses,
) {
    let mut shared_http = None;
    for (region, server) in &config.servers {
        if !remote_master_enabled(*region, server, clients) {
            continue;
        }
        let version_state = version_state(version_states, *region, server);
        let Some(ctx) =
            build_region_context(*region, server, proxy, &mut shared_http, version_state)
        else {
            continue;
        };
        let Some(remote) = build_remote_source(*region, &server.master_remote_source) else {
            continue;
        };
        let cron = server.master_updater_cron.clone();
        info!(
            "{} Master updater (remote accounts via {}) scheduled: {}",
            region.as_str().to_uppercase(),
            server.master_remote_source.url,
            cron
        );
        let updater = Arc::new(MasterUpdater::new(
            ctx,
            Box::new(remote),
            config.git.enabled.then_some(&config.git),
            proxy.clone(),
            config.asset_updater_servers.clone(),
            db.clone(),
            config.master_database.ingest_concurrency,
        ));
        producers.insert(*region, updater.status().clone());
        let job = Job::new_async(cron.as_str(), move |_uuid, _lock| {
            let updater = updater.clone();
            Box::pin(async move { updater.check_update().await })
        });
        add_job(scheduler, *region, &cron, "remote master updater", job).await;
    }
}

fn remote_master_enabled(
    region: ServerRegion,
    server: &crate::config::ServerConfig,
    clients: &ClientMap,
) -> bool {
    !server.master_remote_source.url.is_empty()
        && server.enable_master_updater
        && !server.master_updater_cron.is_empty()
        && !clients.contains_key(&region)
}

/// The region of a remote-account producer, which has no client on this
/// node: its settings, cipher and schema, the node's default HTTP client (for
/// the Nuverse CDN) and the region's shared version state. No accounts, no
/// egress routes, no login gate: the peer logs in.
fn build_region_context(
    region: ServerRegion,
    server: &crate::config::ServerConfig,
    proxy: &Option<String>,
    shared_http: &mut Option<reqwest::Client>,
    version_state: Arc<VersionState>,
) -> Option<Arc<RegionContext>> {
    let http = match shared_http.clone() {
        Some(http) => http,
        None => {
            let http = SekaiClient::build_http_client(proxy.as_deref())
                .map_err(|e| {
                    error!(
                        "{} Failed to build the producer's http client: {}",
                        region.as_str().to_uppercase(),
                        e
                    );
                })
                .ok()?;
            *shared_http = Some(http.clone());
            http
        }
    };
    let schema = load_schema(region, server)?;
    RegionContext::new(region, server.clone(), http, schema, version_state)
        .map(Arc::new)
        .map_err(|e| {
            error!(
                "{} Failed to set up the remote-account producer: {}",
                region.as_str().to_uppercase(),
                e
            );
        })
        .ok()
}

fn load_schema(
    region: ServerRegion,
    server: &crate::config::ServerConfig,
) -> Option<Option<Arc<crate::client::RegionSchema>>> {
    crate::client::RegionSchema::open(region, server)
        .map_err(|e| {
            error!(
                "{} Failed to load schema bundle: {}",
                region.as_str().to_uppercase(),
                e
            );
        })
        .ok()
}

fn build_remote_source(
    region: ServerRegion,
    config: &crate::config::MasterRemoteSourceConfig,
) -> Option<RemoteMasterSource> {
    crate::upstream::build_bulk_internal_http_client()
        .map(|http| RemoteMasterSource::new(region, config, http))
        .map_err(|e| {
            error!(
                "{} Failed to build bulk http client: {}",
                region.as_str().to_uppercase(),
                e
            );
        })
        .ok()
}

async fn schedule_master_syncs(scheduler: &JobScheduler, config: &Config, syncers: &SyncerMap) {
    for (region, syncer) in syncers {
        let cron = config
            .servers
            .get(region)
            .map(|server| server.master_sync.poll_cron.clone())
            .unwrap_or_default();
        if cron.is_empty() {
            continue;
        }
        let region_name = region.as_str().to_uppercase();
        let syncer = syncer.clone();
        info!("{} Master sync poll scheduled: {}", region_name, cron);
        let job = Job::new_async(cron.as_str(), move |_uuid, _lock| {
            let syncer = syncer.clone();
            let region = region_name.clone();
            Box::pin(async move {
                if let Err(e) = syncer.sync_once().await {
                    error!("{} Master sync poll failed: {}", region, e);
                }
            })
        });
        add_job(scheduler, *region, &cron, "master sync poll", job).await;
    }
}

fn version_state(
    states: &VersionStates,
    region: ServerRegion,
    server: &crate::config::ServerConfig,
) -> Arc<VersionState> {
    states
        .get(&region)
        .cloned()
        .unwrap_or_else(|| Arc::new(VersionState::for_server(region, server)))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::*;
    use crate::config::{MasterRemoteSourceConfig, MasterSyncConfig, ServerConfig};

    const KEY: &str = "00112233445566778899aabbccddeeff";
    const IV: &str = "ffeeddccbbaa99887766554433221100";

    fn server_config(root: &std::path::Path) -> ServerConfig {
        let mut server: ServerConfig = serde_yaml::from_str("{}").unwrap();
        server.aes_key_hex = KEY.to_string();
        server.aes_iv_hex = IV.to_string();
        server.version_path = root.join("version.json").to_string_lossy().into_owned();
        server.account_dir = root.join("accounts").to_string_lossy().into_owned();
        server.master_dir = root.join("master").to_string_lossy().into_owned();
        server
    }

    async fn client(
        region: ServerRegion,
        server: ServerConfig,
        cookie_url: Option<String>,
    ) -> Arc<SekaiClient> {
        Arc::new(
            SekaiClient::new(
                region,
                server,
                None,
                cookie_url,
                SekaiClient::build_http_client(None).unwrap(),
                None,
            )
            .await
            .unwrap(),
        )
    }

    #[test]
    fn enablement_and_builder_helpers_cover_all_modes() {
        let root = std::env::temp_dir().join(format!("haruki_scheduler_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut server = server_config(&root);

        let clients = HashMap::new();
        assert!(!remote_master_enabled(ServerRegion::Jp, &server, &clients));
        server.enable_master_updater = true;
        server.master_updater_cron = "0 0 0 1 1 *".to_string();
        server.master_remote_source = MasterRemoteSourceConfig {
            url: "http://127.0.0.1:1/".to_string(),
            token: "token".to_string(),
        };
        assert!(remote_master_enabled(ServerRegion::Jp, &server, &clients));
        assert!(load_schema(ServerRegion::Jp, &server).unwrap().is_none());
        server.nuverse_schema_bundle_path = "/missing/schema".to_string();
        assert!(load_schema(ServerRegion::Cn, &server).is_none());
        assert!(build_remote_source(ServerRegion::Jp, &server.master_remote_source).is_some());

        let states = HashMap::from([(
            ServerRegion::Jp,
            Arc::new(VersionState::for_server(ServerRegion::Jp, &server)),
        )]);
        assert!(Arc::ptr_eq(
            &version_state(&states, ServerRegion::Jp, &server),
            states.get(&ServerRegion::Jp).unwrap()
        ));
        assert!(!Arc::ptr_eq(
            &version_state(&states, ServerRegion::Cn, &server),
            states.get(&ServerRegion::Jp).unwrap()
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    // A remote-account producer has no served client for its region, so it
    // writes through the region's shared version state (the one
    // `/internal/app-identity` uses), not a private one. It builds no client:
    // the state's client slot (its login gate) stays free.
    #[tokio::test]
    async fn a_remote_producer_uses_the_regions_version_state_without_a_client() {
        let root =
            std::env::temp_dir().join(format!("haruki_scheduler_vs_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let server = server_config(&root);
        let states = HashMap::from([(
            ServerRegion::Cn,
            Arc::new(VersionState::for_server(ServerRegion::Cn, &server)),
        )]);
        let state = version_state(&states, ServerRegion::Cn, &server);
        let mut http = None;
        let ctx = build_region_context(ServerRegion::Cn, &server, &None, &mut http, state).unwrap();
        assert!(Arc::ptr_eq(
            ctx.version_state(),
            states.get(&ServerRegion::Cn).unwrap()
        ));
        assert_eq!(ctx.region(), ServerRegion::Cn);
        assert!(http.is_some(), "the http client is shared across regions");
        let state = version_state(&states, ServerRegion::Cn, &server);
        assert!(
            SekaiClient::with_version_state(
                ServerRegion::Cn,
                server.clone(),
                None,
                None,
                http.clone().unwrap(),
                None,
                state,
            )
            .await
            .is_ok(),
            "the producer left the state unattached"
        );
        // An invalid cipher still keeps the producer from being scheduled.
        let mut broken = server.clone();
        broken.aes_key_hex = "zz".to_string();
        let state = version_state(&states, ServerRegion::Cn, &broken);
        assert!(build_region_context(ServerRegion::Cn, &broken, &None, &mut http, state).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    // A remote-account producer borrows a peer's accounts, so the region's
    // own account and egress settings are not its business: an external
    // account provider and egress routes in the config are never contacted
    // (nor is the game host), and the version check and the master come
    // from the peer and the CDN only.
    #[tokio::test]
    async fn a_remote_producer_ignores_the_provider_and_egress_config() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root =
            std::env::temp_dir().join(format!("haruki_scheduler_remote_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("master")).unwrap();
        std::fs::write(
            root.join("version.json"),
            r#"{"appVersion":"6.0.2","appHash":"h","dataVersion":"6.0.0.1","assetVersion":"a"}"#,
        )
        .unwrap();

        // Everything the producer must leave alone: one counting host.
        let forbidden = Arc::new(AtomicUsize::new(0));
        let forbidden_url = crate::test_support::serve(axum::Router::new().fallback({
            let forbidden = forbidden.clone();
            move || {
                forbidden.fetch_add(1, Ordering::SeqCst);
                async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }
            }
        }))
        .await;
        // The peer lending its accounts (login probe) and the CDN.
        let cryptor = sekai_crypto::SekaiCryptor::from_hex(KEY, IV).unwrap();
        let master = cryptor
            .pack(&serde_json::json!({"cards": [{"id": 1}]}))
            .unwrap();
        let probe = crate::upstream::LoginProbeResponse {
            ok: true,
            kind: None,
            message: None,
            data_version: "6.0.0.49".to_string(),
            asset_version: "6.0.0.2".to_string(),
            asset_hash: String::new(),
            cdn_version: 160,
            suite_master_split_path: Vec::new(),
            app_version: "6.0.2".to_string(),
            app_hash: "h".to_string(),
        };
        let peer_hits = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let peer_url = crate::test_support::serve(axum::Router::new().fallback({
            let peer_hits = peer_hits.clone();
            let probe = serde_json::to_vec(&probe).unwrap();
            move |uri: axum::http::Uri| {
                peer_hits.lock().push(uri.path().to_string());
                let (content_type, body) = if uri.path().ends_with("/internal/login-probe") {
                    ("application/json", probe.clone())
                } else {
                    ("application/octet-stream", master.clone())
                };
                async move { ([("content-type", content_type)], body) }
            }
        }))
        .await;

        let mut server = server_config(&root);
        server.enabled = false;
        server.api_url = forbidden_url.clone();
        server.nuverse_master_data_url = peer_url.clone();
        server.enable_master_updater = true;
        server.master_updater_cron = "0 0 0 1 1 *".to_string();
        server.master_remote_source = MasterRemoteSourceConfig {
            url: peer_url.clone(),
            token: "token".to_string(),
        };
        server.egress = vec![crate::config::EgressConfig {
            name: "relay".to_string(),
            url: Some(forbidden_url.clone()),
        }];
        server.account_provider = serde_yaml::from_str(&format!(
            "kind: external\nbase_url: {forbidden_url}\ngroup: g\n\
             token_env: HARUKI_TEST_UNSET_PROVIDER_TOKEN\naccount_keys: [one]\n"
        ))
        .unwrap();
        assert!(matches!(
            server.account_provider,
            crate::config::AccountProviderConfig::External(_)
        ));

        // As `schedule_remote_master_updates` builds it.
        let clients = HashMap::new();
        assert!(remote_master_enabled(ServerRegion::Cn, &server, &clients));
        let state = version_state(&HashMap::new(), ServerRegion::Cn, &server);
        let mut http = None;
        let ctx = build_region_context(ServerRegion::Cn, &server, &None, &mut http, state).unwrap();
        let remote = build_remote_source(ServerRegion::Cn, &server.master_remote_source).unwrap();
        let updater = MasterUpdater::new(
            ctx,
            Box::new(remote),
            None,
            None,
            Vec::new(),
            None,
            crate::ingest_engine::DEFAULT_INGEST_CONCURRENCY,
        );
        updater.check_update().await;

        assert!(root.join("master/cards.json").exists(), "produced");
        assert_eq!(
            *peer_hits.lock(),
            [
                "/internal/login-probe".to_string(),
                "/master-data-160.info".to_string()
            ]
        );
        assert_eq!(
            forbidden.load(Ordering::SeqCst),
            0,
            "no provider, egress route or game host request"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn schedules_each_supported_job_without_running_it() {
        let root =
            std::env::temp_dir().join(format!("haruki_scheduler_jobs_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("accounts")).unwrap();
        std::fs::create_dir_all(root.join("master")).unwrap();
        std::fs::write(
            root.join("version.json"),
            r#"{"appVersion":"1","appHash":"h","dataVersion":"d","assetVersion":"a"}"#,
        )
        .unwrap();

        let cron = "0 0 0 1 1 *".to_string();
        let mut local_server = server_config(&root);
        local_server.require_cookies = true;
        local_server.enable_master_updater = true;
        local_server.master_updater_cron = cron.clone();
        let local = client(
            ServerRegion::Jp,
            local_server.clone(),
            Some("http://127.0.0.1:1/cookie".to_string()),
        )
        .await;
        let clients = HashMap::from([(ServerRegion::Jp, local)]);

        let mut remote_server = server_config(&root);
        remote_server.enable_master_updater = true;
        remote_server.master_updater_cron = cron.clone();
        remote_server.enable_app_hash_updater = true; // deprecated: only warns
        remote_server.master_remote_source = MasterRemoteSourceConfig {
            url: "http://127.0.0.1:1".to_string(),
            token: String::new(),
        };
        remote_server.master_sync = MasterSyncConfig {
            source_url: "http://127.0.0.1:1".to_string(),
            source_token: String::new(),
            poll_cron: cron.clone(),
            notify: Vec::new(),
            compress_bundle: true,
        };

        let mut config: Config = serde_yaml::from_str("backend: {}").unwrap();
        config.servers.insert(ServerRegion::Jp, local_server);
        config.servers.insert(ServerRegion::Cn, remote_server);
        config
            .servers
            .get_mut(&ServerRegion::Cn)
            .unwrap()
            .app_hash_updater_cron = "30 * * * * *".to_string();
        assert_eq!(
            config.deprecated_app_hash_settings(),
            vec![
                "servers.cn.enable_app_hash_updater".to_string(),
                "servers.cn.app_hash_updater_cron".to_string()
            ]
        );
        let states = HashMap::new();
        let syncers = super::super::sync::build_syncers(&config, None, &states);
        let scheduler = JobScheduler::new().await.unwrap();
        schedule_cookie_refreshes(&scheduler, &clients).await;
        let producers = ProducerStatuses::default();
        schedule_local_master_updates(&scheduler, &clients, &config, None, &None, &producers).await;
        schedule_remote_master_updates(
            &scheduler, &clients, &config, None, &states, &None, &producers,
        )
        .await;
        // Both producers (local JP, remote-account CN) are listed for /health.
        assert_eq!(
            producers.snapshot().keys().copied().collect::<Vec<_>>(),
            ["cn", "jp"]
        );
        schedule_master_syncs(&scheduler, &config, &syncers).await;
        add_job(
            &scheduler,
            ServerRegion::Jp,
            "invalid",
            "invalid",
            Job::new_async("invalid", |_uuid, _lock| Box::pin(async {})),
        )
        .await;
        drop(scheduler);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cookie_refresh_runs_every_eight_hours_off_the_hour() {
        use chrono::{Duration, TimeZone, Timelike, Utc};
        let cron = croner::parser::CronParser::builder()
            .seconds(croner::parser::Seconds::Required)
            .build()
            .parse(DEFAULT_COOKIE_REFRESH_CRON)
            .unwrap();
        let mut tick = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let mut ticks = Vec::new();
        for _ in 0..6 {
            tick = cron.find_next_occurrence(&tick, false).unwrap();
            ticks.push(tick);
        }
        assert_eq!(
            ticks
                .iter()
                .map(|t| (t.hour(), t.minute()))
                .collect::<Vec<_>>(),
            vec![(1, 30), (9, 30), (17, 30), (1, 30), (9, 30), (17, 30)]
        );
        assert!(ticks.windows(2).all(|w| w[1] - w[0] == Duration::hours(8)));
    }

    #[tokio::test]
    async fn starts_and_stops_empty_scheduler() {
        let config: Config = serde_yaml::from_str("backend: {}").unwrap();
        let mut scheduler = start_scheduler(
            &HashMap::new(),
            &config,
            None,
            &HashMap::new(),
            &HashMap::new(),
        )
        .await
        .unwrap();
        scheduler.shutdown().await.unwrap();
    }
}
