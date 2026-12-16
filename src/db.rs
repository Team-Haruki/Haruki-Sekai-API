pub mod entity;

use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, Schema};
use tracing::info;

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
    if config.dsn.is_empty() {
        return Err(AppError::DatabaseError(
            "Master Database DSN is empty".to_string(),
        ));
    }
    let mut opts = ConnectOptions::new(&config.dsn);
    opts.max_connections(config.max_connections.max(1))
        .min_connections(1)
        .connect_timeout(std::time::Duration::from_secs(30))
        .acquire_timeout(std::time::Duration::from_secs(30))
        .sqlx_logging(false);
    bounded_statement_cache(&mut opts);

    let db = Database::connect(opts).await.map_err(|e| {
        AppError::DatabaseError(format!("Failed to connect to master database: {}", e))
    })?;

    info!("Master Database initialized successfully (SeaORM)");
    Ok(db)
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
