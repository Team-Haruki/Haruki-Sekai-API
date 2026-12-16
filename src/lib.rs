pub mod api;
pub mod client;
pub mod config;
pub mod crypto;
pub mod db;
pub mod error;
pub mod image_cache;
pub mod ingest;
pub mod ingest_engine;
pub mod models;
pub mod registry;
pub mod relay;
/// The shared accept loop (`sekai_http::server`), re-exported at its old path.
pub use sekai_http::server;
pub mod telemetry;
#[cfg(test)]
pub(crate) mod test_support;
pub mod updater;
pub mod upstream;
pub mod utils;

use crate::client::SekaiClient;
use crate::config::Config;
use sea_orm::DatabaseConnection;
use std::collections::HashMap;
use std::sync::Arc;

/// The outcome the API's read endpoints coalesce on: the upstream status and
/// JSON body, or the error every waiter gets.
pub type CoalescedResult = Result<(u16, Arc<str>), crate::error::AppError>;

/// A shared in-flight upstream call (`sekai_http::coalescer`).
pub type CoalescedCell = sekai_http::coalescer::CoalescedCell<CoalescedResult>;

/// In-process single-flight for read-endpoint responses
/// (`sekai_http::coalescer::RequestCoalescer`).
pub type RequestCoalescer = sekai_http::coalescer::RequestCoalescer<CoalescedResult>;

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    /// Local per-region clients (this node's own accounts). Used by the
    /// updater, image routes, and the internal forwarding endpoint.
    pub clients: HashMap<crate::config::ServerRegion, Arc<SekaiClient>>,
    /// Per-region multi-upstream routers (local client + remote nodes) that
    /// the game API proxy handlers dispatch through.
    pub routers: HashMap<crate::config::ServerRegion, Arc<crate::upstream::RegionRouter>>,
    /// Per-region master-data syncers (regions with master_sync.source_url),
    /// triggered by the owner's webhook and the fallback poll.
    pub syncers: HashMap<crate::config::ServerRegion, Arc<crate::updater::sync::MasterSyncer>>,
    /// Per-region locks serializing version-file writers (master updater,
    /// app-hash updater, master syncer). Shared with the scheduler.
    pub version_locks: HashMap<crate::config::ServerRegion, Arc<tokio::sync::Mutex<()>>>,
    pub db: Option<DatabaseConnection>,
    pub master_db: Option<DatabaseConnection>,
    /// Set while a configured master database that was down at startup has
    /// not answered yet (`/health` reports `degraded`).
    pub master_db_pending: crate::db::PendingConnection,
    /// Empty when Redis is disabled, or until a Redis that was down at
    /// startup answers (`RedisSlot::is_pending`, `/health` degraded).
    pub redis: crate::db::RedisSlot,
    pub jwt_secret: Option<String>,
    pub coalescer: Arc<RequestCoalescer>,
}
