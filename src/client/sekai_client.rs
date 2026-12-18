//! The game client of one region: the account pool, logins, game calls and
//! their recovery, egress failover, and the CP image fetches. The struct and
//! its construction live here; each concern is a module below:
//!
//! - `identity`: the version identity and cookie headers calls are sent with;
//! - `accounts`: the session pool, account reloads and the account watcher;
//! - `calls`: one call through the request funnel (`client::transport`) and
//!   the decoding of its answer;
//! - `login`: serving and version-check logins, the Nuverse login metadata;
//! - `failover`: standby probes, operator switches and failback;
//! - `recovery`: the recovery driver of decoded and raw game calls;
//! - `game_api`: the game API entry points (`get_game_api`, the raw relay);
//! - `images`: CP images and blobs, Nuverse photos and housing thumbnails.

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use reqwest::Client;
use tracing::{info, warn};

use crate::config::{ServerConfig, ServerRegion};
use crate::error::AppError;
use sekai_crypto::SekaiCryptor;

use super::context::RegionContext;
use super::credentials::{self, CredentialSource};
use super::egress::{EgressPool, EgressRoute};
use super::helper::CookieHelper;
use super::login_budget::LoginBudget;
use super::nuverse_schema::NuverseSchemaStore;
use super::protocol::Protocol;
use super::schema_bundles::RegionSchema;
use super::session::AccountSession;
use super::transport::GameTransport;
use super::version_state::VersionState;

mod accounts;
mod calls;
mod failover;
mod game_api;
mod identity;
mod images;
mod login;
mod recovery;

pub struct SekaiClient {
    /// What the region is apart from its accounts: settings, protocol,
    /// cipher, schema bundle, the default HTTP client and the version state.
    ctx: Arc<RegionContext>,
    /// `ctx.region()`, for the many log and metric labels.
    region: ServerRegion,
    cookie_helper: Option<Arc<CookieHelper>>,
    /// The node-wide proxy (cookie service requests).
    proxy: Option<String>,
    /// Request headers other than the identity ones: the region's configured
    /// `headers` and the JP `Cookie`. The identity headers (`X-App-Version`,
    /// `X-App-Hash`, `X-Data-Version`, `X-Asset-Version`) are owned by
    /// [`Self::version_state`] and added to every request from there.
    headers: Arc<Mutex<HashMap<String, String>>>,
    /// Routes to the game API host; requests go out through the active one.
    egress: Arc<EgressPool>,
    /// Rations relogins (`servers.<region>.login_rate`; see
    /// `client::login_budget`).
    login_budget: LoginBudget,
    sessions: Arc<RwLock<Vec<Arc<AccountSession>>>>,
    /// Where the accounts come from (local files, the standby's pushed set,
    /// the account provider): loading, login credentials, login failures.
    credentials: Box<dyn CredentialSource>,
    /// Serializes account reloads (the account watcher, a push, startup).
    reload_lock: tokio::sync::Mutex<()>,
    session_index: AtomicUsize,
    /// Signalled after every account reload; the account pusher
    /// (`updater::account_sync`) waits on it.
    accounts_changed: tokio::sync::Notify,
    /// Serializes cookie refresh (client-wide state) so concurrent requests that
    /// all observe expired cookies do not each hit the cookie service.
    cookie_lock: tokio::sync::Mutex<()>,
    /// How long a CP image fetch may wait for its response headers
    /// ([`IMAGE_HEADER_TIMEOUT`]; tests shorten it).
    image_header_timeout: Duration,
    /// How long a 426 recovery whose relogin was refused with 426 waits for
    /// an app version update ([`recovery::UPGRADE_RETRY_WAIT`]; tests
    /// shorten it).
    upgrade_retry_wait: Duration,
    /// How long the body of a rejection is read for its error message
    /// ([`recovery::REJECTION_BODY_WAIT`]; tests shorten it).
    rejection_body_wait: Duration,
}

/// Bound on a CP image fetch's response headers. The fetch holds the
/// account's api lock until they arrive, so this (with the single attempt)
/// is the longest a stalled image can hold up the game calls queued on that
/// account. The body is read after the lock is released, within the route
/// client's own timeout.
const IMAGE_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

impl SekaiClient {
    /// Build the shared reqwest client. Every region uses identical settings (only
    /// the global proxy varies), so one client is built once in init_app_state and
    /// cloned into each SekaiClient (reqwest::Client is Arc-internal; clones share
    /// the connection pool / TLS config).
    pub fn build_http_client(proxy: Option<&str>) -> Result<Client, AppError> {
        let mut builder = Self::http_client_builder();
        if let Some(proxy_url) = proxy {
            if !proxy_url.is_empty() {
                builder =
                    builder
                        .proxy(reqwest::Proxy::all(proxy_url).map_err(|e| {
                            AppError::NetworkError(format!("Invalid proxy: {}", e))
                        })?);
            }
        }
        builder
            .build()
            .map_err(|e| AppError::NetworkError(e.to_string()))
    }

    fn http_client_builder() -> reqwest::ClientBuilder {
        Client::builder()
            .timeout(Duration::from_secs(45))
            .pool_max_idle_per_host(20)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(60))
    }

    /// HTTP client for one configured egress route: `""` leaves directly from
    /// this node (proxy environment variables ignored), anything else is the
    /// route's proxy URL. Unlike the default client it bounds the connect
    /// phase, so a dead relay node is noticed in seconds, not after the full
    /// request timeout.
    pub fn build_egress_http_client(url: &str) -> Result<Client, AppError> {
        let builder = Self::http_client_builder().connect_timeout(EGRESS_CONNECT_TIMEOUT);
        let builder = if url.is_empty() {
            builder.no_proxy()
        } else {
            // The URL may carry the relay token, so the error names no part of it.
            builder.proxy(
                reqwest::Proxy::all(url)
                    .map_err(|_| AppError::NetworkError("Invalid egress proxy URL".to_string()))?,
            )
        };
        builder
            .build()
            .map_err(|e| AppError::NetworkError(e.to_string()))
    }

    /// Build the region's egress pool. Without `egress` entries the region
    /// keeps the single default route, which is the pre-failover behaviour.
    fn build_egress_pool(
        region: ServerRegion,
        config: &ServerConfig,
        default_client: &Client,
    ) -> Result<EgressPool, AppError> {
        if config.egress.is_empty() {
            return Ok(EgressPool::single(region, default_client.clone()));
        }
        let mut routes: Vec<EgressRoute> = Vec::with_capacity(config.egress.len());
        for (index, egress) in config.egress.iter().enumerate() {
            let name = if egress.name.is_empty() {
                format!("egress{index}")
            } else {
                egress.name.clone()
            };
            if routes.iter().any(|route| route.name == name) {
                return Err(AppError::ParseError(format!(
                    "{} egress name '{}' is used twice",
                    region.as_str(),
                    name
                )));
            }
            let client = match egress.url.as_deref() {
                None => default_client.clone(),
                Some(url) => Self::build_egress_http_client(url)?,
            };
            routes.push(EgressRoute { name, client });
        }
        Ok(EgressPool::new(region, routes, config.egress_failback))
    }

    /// Load a Nuverse schema bundle from disk. The service goes through
    /// [`RegionSchema::open`] instead (version-chosen bundles, staleness,
    /// one store per file); kept for library callers.
    pub fn load_nuverse_schema_store(path: &str) -> Result<NuverseSchemaStore, AppError> {
        let data = fs::read(path).map_err(|e| {
            AppError::IoError(format!(
                "Failed to read nuverse schema bundle {}: {}",
                path, e
            ))
        })?;
        NuverseSchemaStore::from_slice(&data)
    }

    pub async fn new(
        region: ServerRegion,
        config: ServerConfig,
        proxy: Option<String>,
        jp_cookie_url: Option<String>,
        http_client: Client,
        schema: Option<Arc<RegionSchema>>,
    ) -> Result<Self, AppError> {
        let version_state = Arc::new(VersionState::for_server(region, &config));
        Self::with_version_state(
            region,
            config,
            proxy,
            jp_cookie_url,
            http_client,
            schema,
            version_state,
        )
        .await
    }

    /// [`Self::new`] on an existing [`VersionState`] for the region (one per
    /// region and node, shared with the region's updaters and `/internal`).
    /// The state resets this client's login gate on a new app identity, so it
    /// must not belong to another client yet.
    pub async fn with_version_state(
        region: ServerRegion,
        config: ServerConfig,
        proxy: Option<String>,
        jp_cookie_url: Option<String>,
        http_client: Client,
        schema: Option<Arc<RegionSchema>>,
        version_state: Arc<VersionState>,
    ) -> Result<Self, AppError> {
        let ctx = RegionContext::new(region, config, http_client, schema, version_state)?;
        let config = ctx.config();
        let mut headers = HashMap::new();
        for (k, v) in &config.headers {
            headers.insert(k.clone(), v.clone());
        }
        let cookie_helper = if region == ServerRegion::Jp && config.require_cookies {
            jp_cookie_url
                .filter(|url| !url.is_empty())
                .map(|url| Arc::new(CookieHelper::new(&url)))
        } else {
            None
        };
        let egress = Arc::new(Self::build_egress_pool(region, config, ctx.http_client())?);
        let credentials = credentials::for_server(region, config)?;
        let sessions = credentials.initial_sessions();
        let login_budget = LoginBudget::new(region, &config.login_rate);
        let version_state = ctx.version_state();
        // Last, once nothing else can fail: the state is bound to this client.
        if !version_state.attach_gate(egress.clone()) {
            return Err(AppError::Internal(format!(
                "{} version state already belongs to another client",
                region.as_str()
            )));
        }
        version_state.take_configured_headers(&mut headers);
        let client = Self {
            ctx: Arc::new(ctx),
            region,
            cookie_helper,
            proxy,
            headers: Arc::new(Mutex::new(headers)),
            egress,
            login_budget,
            sessions: Arc::new(RwLock::new(sessions)),
            credentials,
            reload_lock: tokio::sync::Mutex::new(()),
            session_index: AtomicUsize::new(0),
            accounts_changed: tokio::sync::Notify::new(),
            cookie_lock: tokio::sync::Mutex::new(()),
            image_header_timeout: IMAGE_HEADER_TIMEOUT,
            upgrade_retry_wait: recovery::UPGRADE_RETRY_WAIT,
            rejection_body_wait: recovery::REJECTION_BODY_WAIT,
        };
        Ok(client)
    }

    pub fn restore_nuverse_master(
        &self,
        body: &[u8],
    ) -> Result<IndexMap<String, serde_json::Value>, AppError> {
        self.ctx.restore_nuverse_master(body)
    }

    pub fn restore_nuverse_api_response(
        &self,
        path: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, AppError> {
        self.ctx.restore_nuverse_api_response(path, body)
    }

    pub async fn init(&self) -> Result<(), AppError> {
        info!(
            "{} Initializing client ({} accounts)...",
            self.region.as_str().to_uppercase(),
            self.credentials.kind().as_str()
        );
        if let Some(ref helper) = self.cookie_helper {
            // A failed initial fetch must not abort init: initialize_clients
            // drops a client whose init errored for the process lifetime, which
            // turns a transient cookie-service outage at startup into a
            // permanent one. Start without cookies instead; requests heal
            // through the CookieExpired recovery path once the service is
            // reachable again.
            match helper.get_cookies(self.proxy.as_deref()).await {
                Ok(cookie) => {
                    self.headers.lock().insert("Cookie".to_string(), cookie);
                }
                Err(e) => warn!(
                    "{} Initial cookie fetch failed ({}); continuing without cookies",
                    self.region.as_str().to_uppercase(),
                    e
                ),
            }
        }
        self.version_state().load().await?;
        self.credentials.prepare().await?;
        self.reload_accounts().await
    }

    /// The protocol the region's game server speaks (from its family): every
    /// family-specific decision of the client asks it.
    pub fn protocol(&self) -> &'static dyn Protocol {
        self.ctx.protocol()
    }

    /// What the region is apart from its accounts (shared with the region's
    /// master producer).
    pub fn context(&self) -> &Arc<RegionContext> {
        &self.ctx
    }

    pub fn region(&self) -> ServerRegion {
        self.region
    }

    /// The region's `servers.<region>` settings.
    pub fn config(&self) -> &ServerConfig {
        self.ctx.config()
    }

    /// The API cipher.
    pub fn cryptor(&self) -> &SekaiCryptor {
        self.ctx.cryptor()
    }

    /// The region's version identity (`VersionState`): every version write
    /// goes through its `apply`.
    pub fn version_state(&self) -> &Arc<VersionState> {
        self.ctx.version_state()
    }

    /// Whether the scheduled cookie refresh applies: the region requires
    /// cookies and has a cookie service.
    pub fn refreshes_cookies(&self) -> bool {
        self.config().require_cookies && self.cookie_helper.is_some()
    }

    /// The settings, for a test that changes them after construction.
    #[cfg(test)]
    pub(crate) fn config_mut(&mut self) -> &mut ServerConfig {
        self.ctx.config_mut()
    }

    /// The request funnel over this client's current state: every request to
    /// the game API host is built and sent through it.
    fn transport(&self) -> GameTransport<'_> {
        GameTransport {
            region: self.region,
            api_url: &self.config().api_url,
            headers: &self.headers,
            version_state: self.version_state(),
            egress: &self.egress,
        }
    }
}

/// Time bounds of a raw game GET whose body the caller streams.
#[derive(Debug, Clone, Copy)]
pub struct RawTimeouts {
    /// Until the response headers arrive, per attempt.
    pub headers: Duration,
    /// The whole request including its body. A large body on a slow route
    /// takes far longer than its headers, so this is only the hard cap: the
    /// caller watches the body for stalls instead (`helper::body_stream`).
    pub total: Duration,
}

pub use super::credentials::SYNCED_ACCOUNTS_FILE;

const EGRESS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// What a login (or the Nuverse metadata probe) reports. It deliberately has
/// no appVersion/appHash: a server-reported app version is never trusted.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LoginResponse {
    #[serde(rename = "sessionToken", default)]
    pub session_token: String,
    #[serde(rename = "dataVersion", default)]
    pub data_version: String,
    #[serde(rename = "assetVersion", default)]
    pub asset_version: String,
    #[serde(rename = "assetHash", default)]
    pub asset_hash: String,
    #[serde(rename = "suiteMasterSplitPath", default)]
    pub suite_master_split_path: Vec<String>,
    #[serde(rename = "cdnVersion", default)]
    pub cdn_version: i32,
    #[serde(rename = "userRegistration", default)]
    pub user_registration: Option<UserRegistration>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct UserRegistration {
    #[serde(
        alias = "userId",
        alias = "userID",
        default,
        deserialize_with = "super::account::null_or_number_to_string"
    )]
    pub user_id: String,
}

#[cfg(test)]
mod tests;
