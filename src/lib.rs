pub mod api;
pub mod auth;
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
    /// Per-region master producers' state (`updater::ProducerStatuses`),
    /// filled in when the scheduler starts them; `/health` lists it.
    pub producers: Arc<crate::updater::ProducerStatuses>,
    /// Per-region version identity (`client::VersionState`), one per
    /// configured region: the region's client's own state when it has one.
    /// Every version-file writer (master updater, master syncer, app-identity
    /// push) goes through it. Shared with the scheduler and the syncers.
    pub version_states: HashMap<crate::config::ServerRegion, Arc<crate::client::VersionState>>,
    pub db: Option<DatabaseConnection>,
    pub master_db: Option<DatabaseConnection>,
    /// Set while a configured master database that was down at startup has
    /// not answered yet (`/health` reports `degraded`).
    pub master_db_pending: crate::db::PendingConnection,
    /// Empty when Redis is disabled, or until a Redis that was down at
    /// startup answers (`RedisSlot::is_pending`, `/health` degraded).
    pub redis: crate::db::RedisSlot,
    /// `backend.sekai_user_jwt_signing_key` when set. Kept for library
    /// users; the API authenticates with `auth`.
    pub jwt_secret: Option<String>,
    /// The public API's authentication (`crate::auth`): the schemes that are
    /// on. The default (`Auth::default()`) refuses every request; open mode
    /// is only `Auth::open()` (`main` builds it from the config with
    /// `Auth::from_settings`).
    pub auth: Arc<crate::auth::Auth>,
    pub coalescer: Arc<RequestCoalescer>,
}

impl AppState {
    /// The version state of `region` (configured in `servers`): the shared
    /// one, else the region's client's, else the process-wide one of its
    /// version file (`VersionState::shared`: the same instance on every
    /// call, so writes through it are serialized).
    pub fn version_state(
        &self,
        region: crate::config::ServerRegion,
    ) -> Option<Arc<crate::client::VersionState>> {
        if let Some(state) = self.version_states.get(&region) {
            return Some(state.clone());
        }
        if let Some(client) = self.clients.get(&region) {
            return Some(client.version_state().clone());
        }
        self.config
            .servers
            .get(&region)
            .map(|server| crate::client::VersionState::shared(region, server))
    }
}
