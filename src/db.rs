pub mod entity;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, Schema};
use tracing::{info, warn};

use crate::config::{DatabaseConfig, RedisConfig};
use crate::error::AppError;

/// Prepared statements kept per pooled PostgreSQL connection, on every pool
/// this crate opens. sqlx caches 100 by default, and SeaORM statements are
/// prepared as *named* statements that stay in the backend until evicted from
/// that cache; a multi-row INSERT with thousands of parameters carries a
/// plan source of hundreds of kilobytes, so a large cache grows each backend
/// without bound (a TW first ingest took one backend to 520 MB and got it
/// OOM-killed). Capacity 0 is worse, not better: sqlx then never closes them.
/// With one entry each new statement closes the previous one.
pub const STATEMENT_CACHE_CAPACITY: usize = 1;

/// Apply [`STATEMENT_CACHE_CAPACITY`] to `opts` (PostgreSQL only; other
/// backends are left as they are).
pub fn bounded_statement_cache(opts: &mut ConnectOptions) -> &mut ConnectOptions {
    opts.map_sqlx_postgres_opts(|o| o.statement_cache_capacity(STATEMENT_CACHE_CAPACITY))
}

pub async fn init_db(config: &DatabaseConfig) -> Result<DatabaseConnection, AppError> {
    if config.dsn.is_empty() {
        return Err(AppError::DatabaseError("Database DSN is empty".to_string()));
    }
    let mut opts = ConnectOptions::new(&config.dsn);
    opts.max_connections(config.max_connections.max(1))
        .min_connections(1)
        .connect_timeout(std::time::Duration::from_secs(30))
        .acquire_timeout(std::time::Duration::from_secs(30))
        .sqlx_logging(false);
    bounded_statement_cache(&mut opts);

    let db = Database::connect(opts)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to connect to database: {}", e)))?;

    create_tables(&db).await?;
    info!("Database initialized successfully (SeaORM)");
    Ok(db)
}

async fn create_tables(db: &DatabaseConnection) -> Result<(), AppError> {
    let backend = db.get_database_backend();
    let schema = Schema::new(backend);
    let stmt = schema
        .create_table_from_entity(entity::SekaiUser)
        .if_not_exists()
        .to_owned();
    db.execute(&stmt)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to create sekai_users: {}", e)))?;
    let stmt = schema
        .create_table_from_entity(entity::SekaiUserServer)
        .if_not_exists()
        .to_owned();
    db.execute(&stmt).await.map_err(|e| {
        AppError::DatabaseError(format!("Failed to create sekai_user_servers: {}", e))
    })?;
    Ok(())
}

pub async fn init_master_db(config: &DatabaseConfig) -> Result<DatabaseConnection, AppError> {
    let db = open_master_db(config, false).await?;
    info!("Master Database initialized successfully (SeaORM)");
    Ok(db)
}

async fn open_master_db(
    config: &DatabaseConfig,
    lazy: bool,
) -> Result<DatabaseConnection, AppError> {
    if config.dsn.is_empty() {
        return Err(AppError::DatabaseError(
            "Master Database DSN is empty".to_string(),
        ));
    }
    let mut opts = ConnectOptions::new(&config.dsn);
    opts.max_connections(config.max_connections.max(1))
        .min_connections(1)
        .connect_lazy(lazy)
        .connect_timeout(std::time::Duration::from_secs(30))
        .acquire_timeout(std::time::Duration::from_secs(30))
        .sqlx_logging(false);
    bounded_statement_cache(&mut opts);

    Database::connect(opts).await.map_err(|e| {
        AppError::DatabaseError(format!("Failed to connect to master database: {}", e))
    })
}

/// Registry state pool size with `registry.blob_store: fs`.
pub const REGISTRY_STATE_POOL: u32 = 4;

/// The registry state pool size: blob row queries (`registry.blob_store: pg`)
/// share the pool and are capped at 4 at once (`registry::blobs`), so the pg
/// store doubles it to leave connections for state writes.
pub fn registry_state_pool_size(blob_store: crate::config::BlobStoreKind) -> u32 {
    match blob_store {
        crate::config::BlobStoreKind::Fs => REGISTRY_STATE_POOL,
        crate::config::BlobStoreKind::Pg => REGISTRY_STATE_POOL * 2,
    }
}

/// Connect to the registry state database (`registry.state_dsn`) and create
/// its tables when missing. Any SeaORM backend works; PostgreSQL is the
/// production target (the value columns are JSONB there).
pub async fn init_registry_state_db(
    dsn: &str,
    max_connections: u32,
) -> Result<DatabaseConnection, AppError> {
    if dsn.trim().is_empty() {
        return Err(AppError::DatabaseError(
            "Registry state DSN is empty".to_string(),
        ));
    }
    let mut opts = ConnectOptions::new(dsn.trim());
    opts.max_connections(max_connections.max(1))
        .min_connections(1)
        .connect_timeout(std::time::Duration::from_secs(30))
        .acquire_timeout(std::time::Duration::from_secs(30))
        .sqlx_logging(false);
    bounded_statement_cache(&mut opts);
    let db = Database::connect(opts).await.map_err(|e| {
        AppError::DatabaseError(format!(
            "Failed to connect to registry state database: {}",
            e
        ))
    })?;
    let schema = Schema::new(db.get_database_backend());
    let stmt = schema
        .create_table_from_entity(entity::RegistryStateEntry)
        .if_not_exists()
        .to_owned();
    db.execute(&stmt)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to create registry_state: {}", e)))?;
    let stmt = schema
        .create_table_from_entity(entity::RegistryPublishHistory)
        .if_not_exists()
        .to_owned();
    db.execute(&stmt).await.map_err(|e| {
        AppError::DatabaseError(format!("Failed to create registry_publish_history: {}", e))
    })?;
    for mut stmt in schema.create_index_from_entity(entity::RegistryPublishHistory) {
        db.execute(stmt.if_not_exists()).await.map_err(|e| {
            AppError::DatabaseError(format!(
                "Failed to create registry_publish_history index: {}",
                e
            ))
        })?;
    }
    info!("Registry state database initialized successfully (SeaORM)");
    Ok(db)
}

/// Create the registry blob table (`registry.blob_store: pg`) on the
/// registry state database when missing.
pub async fn init_registry_blob_table(db: &DatabaseConnection) -> Result<(), AppError> {
    let schema = Schema::new(db.get_database_backend());
    let stmt = schema
        .create_table_from_entity(entity::RegistryBlob)
        .if_not_exists()
        .to_owned();
    db.execute(&stmt)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to create registry_blobs: {}", e)))?;
    for mut stmt in schema.create_index_from_entity(entity::RegistryBlob) {
        db.execute(stmt.if_not_exists()).await.map_err(|e| {
            AppError::DatabaseError(format!("Failed to create registry_blobs index: {}", e))
        })?;
    }
    Ok(())
}

/// Percent-encode a URL userinfo component so passwords containing URL-special
/// characters (@ / # : etc.) do not corrupt the redis:// connection URL.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// First wait between background reconnects of an optional dependency that
/// was down at startup; it doubles up to [`RECONNECT_MAX`].
pub const RECONNECT_MIN: std::time::Duration = std::time::Duration::from_secs(5);
pub const RECONNECT_MAX: std::time::Duration = std::time::Duration::from_secs(60);

fn next_reconnect_delay(delay: std::time::Duration) -> std::time::Duration {
    (delay * 2).min(RECONNECT_MAX)
}

/// The Redis connection of the API server. Redis only backs the response
/// and auth caches, so it is optional at startup: when it cannot be reached
/// the slot starts empty (the caches are skipped, exactly as with
/// `redis.enabled: false`) and a background task fills it once Redis
/// answers. After that the connection manager reconnects by itself.
#[derive(Clone, Default)]
pub struct RedisSlot {
    manager: Arc<OnceLock<redis::aio::ConnectionManager>>,
    configured: bool,
}

impl RedisSlot {
    /// A slot holding an established connection.
    pub fn connected(manager: redis::aio::ConnectionManager) -> Self {
        let slot = Self {
            manager: Arc::new(OnceLock::new()),
            configured: true,
        };
        let _ = slot.manager.set(manager);
        slot
    }

    /// A configured slot with no connection yet.
    pub(crate) fn pending() -> Self {
        Self {
            manager: Arc::new(OnceLock::new()),
            configured: true,
        }
    }

    /// The connection, once there is one.
    pub fn get(&self) -> Option<&redis::aio::ConnectionManager> {
        self.manager.get()
    }

    /// Redis is configured but not connected yet (down at startup).
    pub fn is_pending(&self) -> bool {
        self.configured && self.manager.get().is_none()
    }
}

impl From<Option<redis::aio::ConnectionManager>> for RedisSlot {
    fn from(manager: Option<redis::aio::ConnectionManager>) -> Self {
        manager.map(Self::connected).unwrap_or_default()
    }
}

/// Connect Redis when `redis.enabled`. Unreachable at startup is not fatal:
/// the slot starts empty and fills in the background (see [`RedisSlot`]).
pub async fn connect_redis(config: &RedisConfig) -> RedisSlot {
    if !config.enabled {
        return RedisSlot::default();
    }
    match init_redis(config).await {
        Ok(manager) => RedisSlot::connected(manager),
        Err(e) => {
            warn!(
                "Redis unavailable at startup ({}); serving without the response and auth \
caches and reconnecting in the background",
                e
            );
            let slot = RedisSlot::pending();
            let config = config.clone();
            let manager = slot.manager.clone();
            tokio::spawn(async move {
                let mut delay = RECONNECT_MIN;
                loop {
                    tokio::time::sleep(delay).await;
                    match init_redis(&config).await {
                        Ok(connected) => {
                            let _ = manager.set(connected);
                            info!("Redis connected; response and auth caches enabled");
                            return;
                        }
                        Err(e) => {
                            delay = next_reconnect_delay(delay);
                            warn!(
                                "Redis still unavailable ({}); next attempt in {} s",
                                e,
                                delay.as_secs()
                            );
                        }
                    }
                }
            });
            slot
        }
    }
}

/// Whether an optional dependency that was down at startup has come up.
/// The default is "not pending" (connected at startup, or not configured).
#[derive(Clone, Default)]
pub struct PendingConnection(Arc<AtomicBool>);

impl PendingConnection {
    pub fn is_pending(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn pending() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }

    fn resolve(&self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Bound of the startup reachability check of the master database.
const MASTER_DB_STARTUP_PING: std::time::Duration = std::time::Duration::from_secs(10);

/// Open the master database pool when `master_database.enabled`. The pool
/// connects lazily, so a database that is down at startup is not fatal: the
/// pool reconnects on use (a failed in-sync ingest is retried on the next
/// tick) and the returned [`PendingConnection`] stays set until a background
/// ping succeeds. An empty DSN is still a configuration error. The users
/// database is deliberately not handled this way: see `init_db`.
pub async fn connect_master_db(
    config: &DatabaseConfig,
) -> Result<(Option<DatabaseConnection>, PendingConnection), AppError> {
    connect_master_db_within(config, MASTER_DB_STARTUP_PING).await
}

async fn connect_master_db_within(
    config: &DatabaseConfig,
    ping_bound: std::time::Duration,
) -> Result<(Option<DatabaseConnection>, PendingConnection), AppError> {
    if !config.enabled {
        return Ok((None, PendingConnection::default()));
    }
    let db = open_master_db(config, true).await?;
    let reachable = matches!(
        tokio::time::timeout(ping_bound, db.ping()).await,
        Ok(Ok(()))
    );
    if reachable {
        info!("Master Database initialized successfully (SeaORM)");
        return Ok((Some(db), PendingConnection::default()));
    }
    warn!(
        "Master database unavailable at startup; ingest waits for it (the pool reconnects on \
use), checking again in the background"
    );
    let pending = PendingConnection::pending();
    tokio::spawn({
        let db = db.clone();
        let pending = pending.clone();
        async move {
            let mut delay = RECONNECT_MIN;
            loop {
                tokio::time::sleep(delay).await;
                if matches!(
                    tokio::time::timeout(ping_bound, db.ping()).await,
                    Ok(Ok(()))
                ) {
                    pending.resolve();
                    info!("Master database reachable");
                    return;
                }
                delay = next_reconnect_delay(delay);
                warn!(
                    "Master database still unavailable; next check in {} s",
                    delay.as_secs()
                );
            }
        }
    });
    Ok((Some(db), pending))
}

/// The API server's databases and cache.
pub struct Dependencies {
    pub db: Option<DatabaseConnection>,
    pub redis: RedisSlot,
    pub master_db: Option<DatabaseConnection>,
    pub master_db_pending: PendingConnection,
}

/// Connect the API server's dependencies at startup. Redis and the master
/// database may be down ([`connect_redis`], [`connect_master_db`]); the
/// users database may not: with `database.enabled` an unreachable or broken
/// users database is an error and the server does not start, because
/// without it the auth middleware would serve every route in open mode.
pub async fn connect_dependencies(
    config: &crate::config::Config,
) -> Result<Dependencies, AppError> {
    let db = if config.database.enabled {
        Some(init_db(&config.database).await?)
    } else {
        None
    };
    let redis = connect_redis(&config.redis).await;
    let (master_db, master_db_pending) = connect_master_db(&config.master_database).await?;
    Ok(Dependencies {
        db,
        redis,
        master_db,
        master_db_pending,
    })
}

pub async fn init_redis(config: &RedisConfig) -> Result<redis::aio::ConnectionManager, AppError> {
    let url = if config.password.is_empty() {
        format!("redis://{}:{}", config.host, config.port)
    } else {
        format!(
            "redis://:{}@{}:{}",
            percent_encode(&config.password),
            config.host,
            config.port
        )
    };
    let client = redis::Client::open(url)
        .map_err(|e| AppError::DatabaseError(format!("Failed to create Redis client: {}", e)))?;
    let manager = redis::aio::ConnectionManager::new(client)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to connect to Redis: {}", e)))?;
    let mut conn = manager.clone();
    let _: String = redis::cmd("PING")
        .query_async(&mut conn)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Redis ping failed: {}", e)))?;

    info!("Redis connection established");
    Ok(manager)
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};

    use super::*;

    /// Named prepared statements left in the pool's single backend after a
    /// handful of distinct statements went through SeaORM.
    async fn prepared_after_distinct_statements(db: &DatabaseConnection) -> i64 {
        for n in 0..8 {
            db.query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                format!("SELECT $1::int + {n} AS v"),
                [1.into()],
            ))
            .await
            .unwrap();
        }
        let pool = db.get_postgres_connection_pool();
        let mut conn = pool.acquire().await.unwrap();
        // Unnamed: the probe itself leaves nothing behind.
        sea_orm::sqlx::query_scalar(
            "SELECT count(*) FROM pg_prepared_statements WHERE NOT from_sql",
        )
        .persistent(false)
        .fetch_one(&mut *conn)
        .await
        .unwrap()
    }

    fn closed_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    /// Redis and the master database being down at startup no longer stops
    /// the server; both report as pending until they answer. The users
    /// database still does: without it the API would run in open mode.
    #[tokio::test]
    async fn only_the_users_database_is_required_at_startup() {
        let mut config: crate::config::Config = serde_yaml::from_str("backend: {}").unwrap();
        config.redis.enabled = true;
        config.redis.host = "127.0.0.1".to_string();
        config.redis.port = closed_port();
        let redis = connect_redis(&config.redis).await;
        assert!(redis.is_pending());
        assert!(redis.get().is_none());

        config.master_database = DatabaseConfig {
            enabled: true,
            dsn: format!("postgres://user:pass@127.0.0.1:{}/master", closed_port()),
            max_connections: 1,
            ingest_concurrency: 1,
        };
        let (master, pending) = connect_master_db_within(
            &config.master_database,
            std::time::Duration::from_millis(300),
        )
        .await
        .unwrap();
        assert!(master.is_some(), "the pool exists and reconnects on use");
        assert!(pending.is_pending());

        // An empty master DSN is still a configuration error.
        config.master_database.dsn = String::new();
        assert!(connect_master_db(&config.master_database).await.is_err());
        config.master_database.enabled = false;
        let (master, pending) = connect_master_db(&config.master_database).await.unwrap();
        assert!(master.is_none() && !pending.is_pending());

        // A configured users database that cannot be opened is fatal.
        let missing = std::env::temp_dir()
            .join(format!("haruki_missing_{}", uuid::Uuid::new_v4()))
            .join("users.db");
        config.redis.enabled = false;
        config.database = DatabaseConfig {
            enabled: true,
            dsn: format!("sqlite://{}?mode=rw", missing.display()),
            max_connections: 1,
            ingest_concurrency: 1,
        };
        assert!(matches!(
            connect_dependencies(&config).await,
            Err(AppError::DatabaseError(_))
        ));
        // A reachable one, Redis off: nothing pending.
        config.database.dsn = "sqlite::memory:".to_string();
        let deps = connect_dependencies(&config).await.unwrap();
        assert!(deps.db.is_some());
        assert!(!deps.redis.is_pending() && deps.redis.get().is_none());
        assert!(deps.master_db.is_none() && !deps.master_db_pending.is_pending());
    }

    #[test]
    fn reconnect_delay_doubles_to_a_minute() {
        let mut delay = RECONNECT_MIN;
        let mut seen = Vec::new();
        for _ in 0..6 {
            seen.push(delay.as_secs());
            delay = next_reconnect_delay(delay);
        }
        assert_eq!(seen, [5, 10, 20, 40, 60, 60]);
    }

    /// Every pool `db` opens keeps at most one prepared statement per
    /// connection, like the ingest targets: the users, master and registry
    /// state pools all took sqlx's default of 100.
    #[tokio::test]
    #[ignore] // Requires PostgreSQL (HARUKI_TEST_REGISTRY_DSN)
    async fn every_pool_keeps_one_prepared_statement_postgres() {
        let dsn = std::env::var("HARUKI_TEST_REGISTRY_DSN")
            .unwrap_or_else(|_| "postgres://haruki:sekai@localhost:5432/registry_test".to_string());
        let config = DatabaseConfig {
            enabled: true,
            dsn: dsn.clone(),
            max_connections: 1,
            ingest_concurrency: 1,
        };
        let users = init_db(&config).await.unwrap();
        let master = init_master_db(&config).await.unwrap();
        let state = init_registry_state_db(&dsn, 1).await.unwrap();
        for (name, db) in [("users", users), ("master", master), ("state", state)] {
            let prepared = prepared_after_distinct_statements(&db).await;
            assert!(
                prepared <= STATEMENT_CACHE_CAPACITY as i64,
                "{name}: {prepared} prepared statements left in the backend"
            );
        }
    }
}
