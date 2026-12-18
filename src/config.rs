//! The YAML config every binary reads (`CONFIG_PATH`). Loading
//! (`load`), secret indirection (`secrets`: `X_env` / `X_file` for every
//! secret field), region roles (`roles`) and the startup checks
//! (`validate`, `strict_config`) live in the submodules; see
//! `docs/configuration.md`.

use serde::Deserialize;
use std::collections::HashMap;
use std::net::SocketAddr;

mod auth;
mod deprecations;
mod load;
mod roles;
mod secrets;
mod validate;

pub use auth::{
    AuthSettings, HydraSettings, IntrospectionSettings, SimpleJwtSettings, REGION_SCOPE_PLACEHOLDER,
};
pub use deprecations::{Deprecated, DEPRECATIONS_DOC};
pub use load::ConfigFile;
pub use roles::{MasterRole, RegionRoles, ServeRole};
pub use validate::{ConfigProblem, Program};

/// Re-exported from `sekai-core`, where every role shares it.
pub use sekai_core::{ProtocolFamily, ServerRegion};

#[derive(Debug, Clone, Deserialize)]
pub struct RedisConfig {
    #[serde(default)]
    pub enabled: bool,
    // Field-level defaults must match `impl Default`: a *partial* `redis:`
    // section takes these, while a fully absent section takes the Default impl.
    #[serde(default = "default_redis_host")]
    pub host: String,
    #[serde(default = "default_redis_port")]
    pub port: u16,
    #[serde(default)]
    pub password: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BackendConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Default log level for this crate's targets; the RUST_LOG env var, when
    /// set, takes precedence.
    #[serde(default = "default_log_level")]
    pub log_level: String,
    #[serde(default)]
    pub sekai_user_jwt_signing_key: String,
    /// Shared secret required (as `Authorization: Bearer <token>`) on this
    /// node's `/internal/*` endpoints. Grants every capability (legacy: kept
    /// valid while `internal_tokens` are rolled out). With it and
    /// `internal_tokens` empty the endpoints are disabled entirely, so a node
    /// never exposes internal forwarding unless explicitly configured.
    #[serde(default)]
    pub internal_token: String,
    /// Optional per-capability tokens (`game_relay`, `account_push`,
    /// `app_identity`, `master_read`, `master_notify`, `egress_admin`,
    /// `metrics`; see `docs/internal-protocol.md`). Each grants only its
    /// capability, in addition to `internal_token`.
    #[serde(default)]
    pub internal_tokens: sekai_internal::CapabilityTokens,
    /// Optional second listener (`host:port`, e.g. a tailnet address) for
    /// `/internal/*` and `/metrics`. When set they are served only there and
    /// the public listener (`host`/`port`) answers 404 for them; empty (the
    /// default) serves everything on the public listener.
    #[serde(default)]
    pub internal_listen: String,
}

impl BackendConfig {
    /// The tokens this node accepts on `/internal/*` and `/metrics`.
    pub fn internal_auth(&self) -> sekai_internal::InternalAuth {
        sekai_internal::InternalAuth::new(&self.internal_token, &self.internal_tokens)
    }

    /// `internal_listen` when set (surrounding whitespace ignored).
    pub fn internal_listen(&self) -> Option<&str> {
        let listen = self.internal_listen.trim();
        (!listen.is_empty()).then_some(listen)
    }

    /// The API's listen addresses: the public one (`host`:`port`) and the
    /// internal one (`internal_listen`) when set. Errors when either is not
    /// an `ip:port` (`internal_listen` takes no host name) or when the two
    /// would claim the same port on the same address (equal, or one of them
    /// a wildcard covering the other). The API checks this before it logs
    /// anything in, so a bad value fails the start without a login round.
    pub fn listen_addrs(&self) -> anyhow::Result<(SocketAddr, Option<SocketAddr>)> {
        let public = format!("{}:{}", self.host, self.port);
        let public: SocketAddr = public.parse().map_err(|e| {
            anyhow::anyhow!("backend.host/port '{public}' is not an ip:port address: {e}")
        })?;
        let Some(listen) = self.internal_listen() else {
            return Ok((public, None));
        };
        let internal: SocketAddr = listen.parse().map_err(|e| {
            anyhow::anyhow!(
                "backend.internal_listen '{listen}' is not an ip:port address \
                 (e.g. \"0.0.0.0:9990\" or \"100.64.0.1:9990\"): {e}"
            )
        })?;
        if addrs_overlap(public, internal) {
            anyhow::bail!(
                "backend.internal_listen {internal} overlaps the public listener {public} \
                 (backend.host/port): use another port"
            );
        }
        Ok((public, Some(internal)))
    }

    /// The startup warning of a binary that has no internal listener (the
    /// master registry, the ingest) when `internal_listen` is set anyway:
    /// the key applies to `haruki-sekai-api` only, so that binary keeps
    /// serving `/internal/*` and `/metrics` on its own listener.
    pub fn internal_listen_ignored(&self, binary: &str) -> Option<String> {
        self.internal_listen().map(|listen| {
            format!(
                "backend.internal_listen ({listen}) is ignored by {binary}: it applies to \
                 haruki-sekai-api only; {binary} serves /internal/* and /metrics on its own listener"
            )
        })
    }
}

/// Whether two listeners would claim the same port on a common address: equal
/// addresses, or a wildcard of the other's family (`::` covers IPv4 too on a
/// dual-stack host). Port 0 (any free port) never collides.
fn addrs_overlap(a: SocketAddr, b: SocketAddr) -> bool {
    if a.port() != b.port() || a.port() == 0 {
        return false;
    }
    let covers = |wild: SocketAddr, other: SocketAddr| {
        wild.ip().is_unspecified() && (wild.is_ipv6() || other.is_ipv4())
    };
    a.ip() == b.ip() || covers(a, b) || covers(b, a)
}

/// How the public API authenticates its callers (`auth`; `docs/auth.md`).
/// Two schemes, each switched on its own: simple JWT (`x-haruki-sekai-token`,
/// the users database) and Hydra OAuth2 access tokens (`Authorization:
/// Bearer`). Both off is open mode. A file without this section runs exactly
/// as before: simple JWT on when the users database and the signing key are
/// both set, open otherwise. Resolved by [`Config::auth_settings`].
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub simple_jwt: SimpleJwtConfig,
    #[serde(default)]
    pub hydra: HydraConfig,
}

/// `auth.simple_jwt`: the `x-haruki-sekai-token` JWT (HS256, signed with
/// `backend.sekai_user_jwt_signing_key`), granted per server by the users
/// database (`database`).
#[derive(Debug, Clone, Deserialize)]
pub struct SimpleJwtConfig {
    /// `true`: on, and a missing signing key or users database stops the
    /// start. `false`: off. Absent: on exactly when `database.enabled` and
    /// the signing key are both set (the behaviour before this setting).
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Clock-skew allowance of the `exp` check, in seconds (at most
    /// [`MAX_AUTH_LEEWAY_SECS`]).
    #[serde(default = "default_auth_leeway_secs")]
    pub leeway_secs: u64,
}

impl Default for SimpleJwtConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            leeway_secs: default_auth_leeway_secs(),
        }
    }
}

/// The default clock-skew allowance of a token's time claims (`exp`,
/// `nbf`), per scheme: what the decoder always used.
pub const DEFAULT_AUTH_LEEWAY_SECS: u64 = 60;
/// The largest `leeway_secs` a scheme accepts: past it a time claim would
/// barely limit a token.
pub const MAX_AUTH_LEEWAY_SECS: u64 = 3600;

fn default_auth_leeway_secs() -> u64 {
    DEFAULT_AUTH_LEEWAY_SECS
}

/// `auth.hydra`: JWT access tokens of an Ory Hydra (or any OAuth2 server
/// publishing a JWKS), validated locally against its signing keys.
#[derive(Debug, Clone, Deserialize)]
pub struct HydraConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The `iss` the tokens carry, compared exactly (Hydra's
    /// `urls.self.issuer`, usually with a trailing `/`). Required.
    #[serde(default)]
    pub issuer: String,
    /// Where the signing keys are published. Empty: the issuer (without a
    /// trailing `/`) + `/.well-known/jwks.json`.
    #[serde(default)]
    pub jwks_url: String,
    /// Accepted audiences: a token must name at least one of them in `aud`.
    /// Empty: `aud` is not checked (then `required_scopes`,
    /// `region_scope_template` or `allowed_client_ids` must restrict the
    /// tokens).
    #[serde(default, deserialize_with = "deserialize_one_or_many")]
    pub audience: Vec<String>,
    /// Scopes every token must carry (`scp` list or `scope` string).
    #[serde(default, deserialize_with = "deserialize_one_or_many")]
    pub required_scopes: Vec<String>,
    /// A scope a token must carry for the region it calls, `{region}`
    /// replaced by the region's lower-case code (`sekai:{region}` →
    /// `sekai:jp`). Empty: a token with the required scopes may call every
    /// region.
    #[serde(default)]
    pub region_scope_template: String,
    /// OAuth2 clients whose tokens are accepted (the token's `client_id`).
    /// Empty: any client of the issuer (then `audience`, `required_scopes`
    /// or `region_scope_template` must restrict the tokens).
    #[serde(default, deserialize_with = "deserialize_one_or_many")]
    pub allowed_client_ids: Vec<String>,
    /// Signature algorithms accepted (asymmetric only). Default RS256, ES256.
    #[serde(default = "default_hydra_algorithms")]
    pub algorithms: Vec<String>,
    /// Last fetched key set on disk: loaded at startup, so a restart while
    /// the issuer is unreachable keeps validating tokens. Empty: no disk
    /// cache.
    #[serde(default = "default_hydra_jwks_cache_path")]
    pub jwks_cache_path: String,
    /// Seconds between two scheduled key fetches.
    #[serde(default = "default_hydra_jwks_refresh_secs")]
    pub jwks_refresh_secs: u64,
    /// Least seconds between two fetches a token with an unknown key id
    /// triggers (key rotation; the scheduled fetches do not count); also the
    /// retry interval while no key set is loaded.
    #[serde(default = "default_hydra_jwks_min_refresh_secs")]
    pub jwks_min_refresh_secs: u64,
    /// Bound of one key fetch, in seconds.
    #[serde(default = "default_hydra_jwks_timeout_secs")]
    pub jwks_timeout_secs: u64,
    /// Clock-skew allowance of the `exp` and `nbf` checks, in seconds (at
    /// most [`MAX_AUTH_LEEWAY_SECS`]).
    #[serde(default = "default_auth_leeway_secs")]
    pub leeway_secs: u64,
    /// Opaque (non-JWT) access tokens, checked by the issuer's token
    /// introspection endpoint (RFC 7662). Off by default.
    #[serde(default)]
    pub introspection: HydraIntrospectionConfig,
}

/// `auth.hydra.introspection`: a Bearer token that is not a JWT is asked
/// about at `url` (Hydra's admin `/admin/oauth2/introspect`) and the answer
/// checked like a JWT's claims; answers are cached briefly.
#[derive(Debug, Clone, Deserialize)]
pub struct HydraIntrospectionConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The introspection endpoint (POST, form `token=...`). Required.
    #[serde(default)]
    pub url: String,
    /// Bearer token sent to the endpoint, when it sits behind one (secret:
    /// `token_env` / `token_file`). Empty: none.
    #[serde(default)]
    pub token: String,
    /// Bound of one introspection call, in seconds.
    #[serde(default = "default_introspection_timeout_secs")]
    pub timeout_secs: u64,
    /// How long an answer is reused, in seconds (an active token's never
    /// past its `exp`). 0: every request asks. A revoked token keeps
    /// passing for up to this long.
    #[serde(default = "default_introspection_cache_secs")]
    pub cache_secs: u64,
    /// Most active answers kept at once (inactive ones are kept apart, in
    /// a tenth of this, so a flood of unknown tokens never evicts them).
    #[serde(default = "default_introspection_cache_entries")]
    pub cache_max_entries: usize,
    /// Most calls to the endpoint at once; a request that finds them all
    /// busy waits briefly, then gets a 503. Concurrent requests with the
    /// same uncached token share one call.
    #[serde(default = "default_introspection_max_concurrent")]
    pub max_concurrent: usize,
    /// The prefix every opaque token of the issuer has (Hydra: `ory_at_`).
    /// Set, an opaque token without it is refused locally (401), never sent
    /// to the endpoint. Empty: every opaque token is asked about.
    #[serde(default)]
    pub token_prefix: String,
}

impl Default for HydraIntrospectionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            token: String::new(),
            timeout_secs: default_introspection_timeout_secs(),
            cache_secs: default_introspection_cache_secs(),
            cache_max_entries: default_introspection_cache_entries(),
            max_concurrent: default_introspection_max_concurrent(),
            token_prefix: String::new(),
        }
    }
}

fn default_introspection_timeout_secs() -> u64 {
    5
}
fn default_introspection_cache_secs() -> u64 {
    60
}
fn default_introspection_cache_entries() -> usize {
    10_000
}
fn default_introspection_max_concurrent() -> usize {
    16
}

impl Default for HydraConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            issuer: String::new(),
            jwks_url: String::new(),
            audience: Vec::new(),
            required_scopes: Vec::new(),
            region_scope_template: String::new(),
            allowed_client_ids: Vec::new(),
            algorithms: default_hydra_algorithms(),
            jwks_cache_path: default_hydra_jwks_cache_path(),
            jwks_refresh_secs: default_hydra_jwks_refresh_secs(),
            jwks_min_refresh_secs: default_hydra_jwks_min_refresh_secs(),
            jwks_timeout_secs: default_hydra_jwks_timeout_secs(),
            leeway_secs: default_auth_leeway_secs(),
            introspection: HydraIntrospectionConfig::default(),
        }
    }
}

fn default_hydra_algorithms() -> Vec<String> {
    vec!["RS256".to_string(), "ES256".to_string()]
}
fn default_hydra_jwks_cache_path() -> String {
    "Data/auth/hydra_jwks.json".to_string()
}
fn default_hydra_jwks_refresh_secs() -> u64 {
    300
}
fn default_hydra_jwks_min_refresh_secs() -> u64 {
    30
}
fn default_hydra_jwks_timeout_secs() -> u64 {
    5
}

/// A list setting that also takes a single string (`audience: "api"`).
fn deserialize_one_or_many<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<OneOrMany>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(OneOrMany::One(value)) if value.is_empty() => Vec::new(),
        Some(OneOrMany::One(value)) => vec![value],
        Some(OneOrMany::Many(values)) => values,
    })
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}
fn default_port() -> u16 {
    9999
}
fn default_log_level() -> String {
    "info".to_string()
}
fn default_redis_host() -> String {
    "localhost".to_string()
}
fn default_redis_port() -> u16 {
    6379
}

fn default_nuverse_schema_bundle_path() -> String {
    "Data/structures/nuverse_schema_bundle.json".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub dsn: String,
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
    /// Master-data ingest only: JSON files ingested at once. Each file keeps a
    /// few row batches in memory, so this is the ingest memory knob on a
    /// shared node.
    #[serde(default = "default_ingest_concurrency")]
    pub ingest_concurrency: usize,
}

fn default_max_connections() -> u32 {
    10
}

/// Files ingested concurrently by default. Each in-flight file holds at most
/// a few row batches in memory, so this bounds the ingest footprint on a
/// shared node; raise it via `master_database.ingest_concurrency` where RAM
/// allows. Also `ingest_engine::DEFAULT_INGEST_CONCURRENCY`.
pub const DEFAULT_INGEST_CONCURRENCY: usize = 2;

fn default_ingest_concurrency() -> usize {
    DEFAULT_INGEST_CONCURRENCY
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dsn: String::new(),
            max_connections: default_max_connections(),
            ingest_concurrency: default_ingest_concurrency(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum GitSigningFormat {
    #[default]
    #[serde(alias = "openpgp")]
    Gpg,
    Ssh,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub sign_commits: bool,
    #[serde(default)]
    pub signing_format: GitSigningFormat,
    #[serde(default)]
    pub signing_key: String,
    #[serde(default)]
    pub signing_program: String,
    /// Proxy override for git's networked commands. Absent inherits the
    /// top-level `proxy`; an empty string forces a direct connection even when
    /// the top-level proxy is set. Lets a node route git through a proxy
    /// without dragging every other outbound consumer along with it.
    #[serde(default)]
    pub proxy: Option<String>,
}

/// A remote Haruki Sekai API node that can serve this region's game API calls
/// (reached over a private network, e.g. a VPN address). Targets are tried
/// in ascending `priority` order; the local client participates with the
/// region's `local_priority` (default 0), so with all defaults local is
/// preferred and remotes (default 10) are fallbacks. Set an upstream's
/// priority below `local_priority` to prefer it (geo/QPS routing).
#[derive(Debug, Clone, Deserialize)]
pub struct UpstreamConfig {
    /// Base URL of the remote node, e.g. `http://<remote-node>:9999`.
    pub url: String,
    /// Bearer for the remote node's `/internal/sekai-api` and
    /// `/internal/sekai-image`: its `backend.internal_tokens.game_relay`, or
    /// its legacy `backend.internal_token`.
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_upstream_priority")]
    pub priority: i32,
    /// Optional display name for logs; defaults to the URL.
    #[serde(default)]
    pub name: String,
}

fn default_upstream_priority() -> i32 {
    10
}

/// One way out to the region's game server. The account node keeps accounts,
/// sessions and keys; an egress only decides which IP the game sees. Routes
/// are listed in preference order: the first is the primary, the rest are
/// standbys the client fails over to when logins fail on the active route but
/// succeed through another one (see `client::egress`).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct EgressConfig {
    /// Display name for logs, `/health` and `/internal/egress`; defaults to
    /// `egress<index>`. The URL is never used as a name: it can carry the
    /// relay token.
    #[serde(default)]
    pub name: String,
    /// Proxy URL for this route (an HTTP CONNECT proxy on another node, e.g.
    /// `http://<node>:<port>`). Absent inherits the top-level `proxy`; an
    /// empty string forces a direct connection.
    #[serde(default)]
    pub url: Option<String>,
}

/// How a region returns to its primary egress after a failover.
#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EgressFailback {
    /// Probe the primary with one login on a long, growing interval and
    /// switch back when it succeeds.
    #[default]
    Auto,
    /// Stay on the standby until an operator switches back through
    /// `PUT /internal/egress`.
    Manual,
}

/// A peer node to notify (webhook) after this node updates a region's master
/// data locally.
#[derive(Debug, Clone, Deserialize)]
pub struct MasterSyncPeer {
    /// Base URL of the peer node, e.g. `http://<peer-node>:9999`.
    pub url: String,
    /// Bearer the receiver checks, which depends on what it is (see
    /// `docs/internal-protocol.md`): a haruki-sekai-api node takes its
    /// `backend.internal_tokens.<capability>` or its legacy
    /// `backend.internal_token` (`master_notify` for `master_sync.notify` and
    /// `registry.subscribers`, `app_identity` for `registry.account_nodes`);
    /// a master_registry takes its `registry.token`; a master_ingest its
    /// `ingest.webhook_token`.
    #[serde(default)]
    pub token: String,
}

/// A node this region's accounts are pushed to.
#[derive(Debug, Clone, Deserialize)]
pub struct AccountSyncPeer {
    /// Base URL of the standby node, e.g. `http://<standby-node>:9999`.
    pub url: String,
    /// Bearer for the standby's `/internal/accounts`: its
    /// `backend.internal_tokens.account_push`, or its legacy
    /// `backend.internal_token`.
    #[serde(default)]
    pub token: String,
    /// Optional display name for logs; defaults to the URL.
    #[serde(default)]
    pub name: String,
}

/// Central account distribution. One node (the master) owns a region's
/// account files and pushes them to standby nodes, which keep them on disk
/// and stay logged out. A standby serves with them only when requests reach
/// it and it cannot hand them to the master (its `upstreams` entry), i.e.
/// when the master is down. Accounts are never pulled: a standby cannot ask
/// for credentials, it can only be given them.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct AccountSyncConfig {
    /// Master side: standby nodes to push this region's accounts to (at
    /// startup, when the account directory changes, and every 10 minutes).
    /// The request carries the credentials: each URL must be reachable only
    /// over an encrypted overlay (VPN) or be `https://`.
    #[serde(default)]
    pub peers: Vec<AccountSyncPeer>,
    /// Standby side: accept accounts pushed to `POST /internal/accounts`.
    /// The region then loads only the pushed set
    /// (`<account_dir>/synced-accounts.json`) and logs an account in on its
    /// first use instead of at load.
    #[serde(default)]
    pub receive: bool,
}

/// Remote account source for master production: this node runs the region's
/// master updater itself (download, unpack, ingest, git push all local) but
/// borrows a peer node's game accounts for the two steps that need them — the
/// login-derived version probe and (CP servers) the authenticated master-split
/// fetch, which the peer relays as an untouched encrypted byte stream so it
/// never pays the decode memory cost.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct MasterRemoteSourceConfig {
    /// Base URL of the account node, e.g. `http://<account-node>:9999`. Empty
    /// disables remote-source mode.
    #[serde(default)]
    pub url: String,
    /// Bearer for the account node's `/internal/login-probe` and
    /// `/internal/game-stream`: its `backend.internal_tokens.game_relay`, or
    /// its legacy `backend.internal_token`.
    #[serde(default)]
    pub token: String,
}

/// Master-data synchronization between nodes. Each region has one "owner" node
/// (the one running the master updater with its own accounts); peer nodes pull
/// that region's master data from the owner over the internal network instead
/// of downloading it from the game/CDN themselves.
#[derive(Debug, Clone, Deserialize)]
pub struct MasterSyncConfig {
    /// Owner node to pull this region's master data from (base URL). Empty
    /// disables pulling on this node.
    #[serde(default)]
    pub source_url: String,
    /// Bearer for the owner's `/internal/master/{server}/*`: its
    /// `backend.internal_tokens.master_read`, or its legacy
    /// `backend.internal_token`.
    #[serde(default)]
    pub source_token: String,
    /// Cron for fallback version polling against the owner (6-field). Empty
    /// disables polling; the owner's webhook then is the only trigger.
    #[serde(default)]
    pub poll_cron: String,
    /// Peers this node notifies after it updates the region's master data
    /// itself (i.e. when this node is the owner).
    #[serde(default)]
    pub notify: Vec<MasterSyncPeer>,
    /// Ask the owner for a compressed bundle (`Accept-Encoding`). Turn it off
    /// when the owner is on the same host or network, e.g. a master registry
    /// pulling from its local node: compressing and decompressing the whole
    /// master directory then costs more CPU than the transfer saves.
    #[serde(default = "default_true")]
    pub compress_bundle: bool,
}

impl Default for MasterSyncConfig {
    fn default() -> Self {
        Self {
            source_url: String::new(),
            source_token: String::new(),
            poll_cron: String::new(),
            notify: Vec::new(),
            compress_bundle: true,
        }
    }
}

/// Freshness/staleness windows (seconds, fractions allowed) for the cached
/// read endpoints (ranking / system / information, profile, housing
/// competition list). A caller skips the cache read for one request with
/// `?cache=false`. Per-region so a hot
/// region can be tuned without affecting the others. Fractional values matter
/// for a periodic poller: a freshness window at or above the poll interval
/// makes alternating polls hit a still-fresh entry and read duplicate data,
/// halving the effective sampling rate — set the window to about half the poll
/// interval (e.g. `0.5` against a 1 s poller) so every poll serves the previous
/// refresh and triggers the next one.
#[derive(Debug, Clone, Deserialize)]
pub struct CacheTtlConfig {
    /// Freshness window for the event ranking top100 endpoint.
    #[serde(default = "default_ranking_top100_ttl")]
    pub ranking_top100: f64,
    /// Freshness window for the event ranking-border endpoint.
    #[serde(default = "default_ranking_border_ttl")]
    pub ranking_border: f64,
    /// Freshness window for /system and /information.
    #[serde(rename = "static", default = "default_static_ttl")]
    pub static_endpoints: f64,
    /// How long a user profile response is reused for the same target user.
    /// Never served stale (`max_stale` does not apply); 0 disables it.
    #[serde(default = "default_per_target_ttl")]
    pub profile: f64,
    /// How long a full MySekai housing competition list (`isLottery=false`)
    /// is reused; a lottery draw is never cached. Never served stale
    /// (`max_stale` does not apply); 0 disables it.
    #[serde(default = "default_per_target_ttl")]
    pub housing_list: f64,
    /// How long past its freshness window a cached response may still be served
    /// while a background revalidation refreshes it (stale-while-revalidate).
    /// Also bounds how long an unreachable upstream is masked by stale data.
    /// 0 disables stale serving.
    #[serde(default = "default_max_stale")]
    pub max_stale: f64,
}

fn default_ranking_top100_ttl() -> f64 {
    1.0
}

fn default_ranking_border_ttl() -> f64 {
    30.0
}

fn default_static_ttl() -> f64 {
    300.0
}

fn default_max_stale() -> f64 {
    30.0
}

/// Short enough to only absorb repeats of the same request arriving within
/// seconds of each other (about a tenth of the profile calls).
fn default_per_target_ttl() -> f64 {
    5.0
}

impl Default for CacheTtlConfig {
    fn default() -> Self {
        Self {
            ranking_top100: default_ranking_top100_ttl(),
            ranking_border: default_ranking_border_ttl(),
            static_endpoints: default_static_ttl(),
            profile: default_per_target_ttl(),
            housing_list: default_per_target_ttl(),
            max_stale: default_max_stale(),
        }
    }
}

/// A region's login budget (`servers.<region>.login_rate`): a token bucket
/// that rations relogins (recoveries, logins before first use) so a loop
/// cannot send the game several logins a second from one IP (2026-11-12).
/// Logins of an account load (startup, an account-set change) and
/// version-check logins are never refused by it. A relogin over budget fails at once,
/// like one refused by the login gate.
#[derive(Debug, Clone, Deserialize)]
pub struct LoginRateConfig {
    /// Bucket size: how many relogins may go out back to back. 0 (default)
    /// is twice the region's account count, at least
    /// [`DEFAULT_LOGIN_BURST_MIN`].
    #[serde(default)]
    pub burst: u32,
    /// Refill per minute, fractions allowed. 0 turns the budget off (logged
    /// at startup); a negative or non-finite value (`-6`, `.inf`, `.nan`)
    /// is a config error rather than a silent off switch.
    #[serde(
        default = "default_login_rate_per_minute",
        deserialize_with = "deserialize_login_rate_per_minute"
    )]
    pub per_minute: f64,
}

fn deserialize_login_rate_per_minute<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = f64::deserialize(deserializer)?;
    if value.is_finite() && value >= 0.0 {
        Ok(value)
    } else {
        Err(serde::de::Error::custom(format!(
            "login_rate.per_minute must be a finite number >= 0 (0 turns the budget off), got {value}"
        )))
    }
}

/// The smallest derived [`LoginRateConfig::burst`].
pub const DEFAULT_LOGIN_BURST_MIN: u32 = 10;
/// [`LoginRateConfig::per_minute`] when unset.
pub const DEFAULT_LOGIN_RATE_PER_MINUTE: f64 = 6.0;

fn default_login_rate_per_minute() -> f64 {
    DEFAULT_LOGIN_RATE_PER_MINUTE
}

impl Default for LoginRateConfig {
    fn default() -> Self {
        Self {
            burst: 0,
            per_minute: DEFAULT_LOGIN_RATE_PER_MINUTE,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum AccountProviderConfig {
    #[default]
    Local,
    External(ExternalAccountProviderConfig),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "ExternalAccountProviderFields")]
pub struct ExternalAccountProviderConfig {
    pub base_url: String,
    pub group: String,
    /// Environment variable holding the provider's project token. Set this
    /// or `token_file`, not both; a block with neither key does not parse
    /// (as when `token_env` was the only, required, key).
    pub token_env: String,
    /// File holding the project token (trailing line breaks dropped), as an
    /// alternative to `token_env`.
    pub token_file: String,
    pub account_keys: Vec<String>,
    /// Keys of the block no setting reads. serde_ignored cannot see into the
    /// internally tagged `account_provider`, so the block collects them and
    /// the loader reports them as unknown keys.
    pub unknown_keys: Vec<String>,
}

/// The `kind: external` block as written.
#[derive(Deserialize)]
struct ExternalAccountProviderFields {
    base_url: String,
    group: String,
    #[serde(default)]
    token_env: Option<String>,
    #[serde(default)]
    token_file: Option<String>,
    account_keys: Vec<String>,
    #[serde(flatten)]
    unknown: secrets::Raw,
}

impl TryFrom<ExternalAccountProviderFields> for ExternalAccountProviderConfig {
    type Error = &'static str;

    fn try_from(fields: ExternalAccountProviderFields) -> Result<Self, Self::Error> {
        if fields.token_env.is_none() && fields.token_file.is_none() {
            return Err("account_provider (kind: external) needs token_env or token_file");
        }
        Ok(Self {
            base_url: fields.base_url,
            group: fields.group,
            token_env: fields.token_env.unwrap_or_default(),
            token_file: fields.token_file.unwrap_or_default(),
            account_keys: fields.account_keys,
            unknown_keys: fields.unknown.into_keys(),
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    /// Declared serving role (`account`, `standby`, `router_only`, `none`).
    /// Absent: inferred from `enabled`, `account_sync.receive`,
    /// `account_provider` and `upstreams`, which still decide what the node
    /// does; a declared role that disagrees with them is a config problem.
    #[serde(default)]
    pub serve: Option<ServeRole>,
    /// Declared master role (`owner`, `syncer`, `remote_producer`, `none`).
    /// Absent: inferred from `enable_master_updater`, `master_updater_cron`,
    /// `master_sync.source_url` and `master_remote_source.url`, which still
    /// decide; a declared role that disagrees is a config problem.
    #[serde(default)]
    pub master: Option<MasterRole>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub master_dir: String,
    #[serde(default)]
    pub version_path: String,
    #[serde(default)]
    pub account_dir: String,
    /// Local files by default. TW/KR/CN can use pinned external accounts.
    #[serde(default)]
    pub account_provider: AccountProviderConfig,
    #[serde(default)]
    pub api_url: String,
    #[serde(default)]
    pub nuverse_master_data_url: String,
    /// TW/KR/CN: the schema bundle file restored with (fixed), or a
    /// directory of versioned bundle sets to choose from by the region's
    /// version (`client::schema_bundles`).
    #[serde(default = "default_nuverse_schema_bundle_path")]
    pub nuverse_schema_bundle_path: String,
    /// TW/KR/CN: a directory of versioned bundle sets
    /// (`<name>/manifest.json` + `nuverse_schema_bundle.json`, as
    /// `Data/structures/`), chosen by the major.minor of the region's data
    /// version and rechosen when it moves. Set: wins over
    /// `nuverse_schema_bundle_path`. Empty (default): that path decides.
    #[serde(default)]
    pub nuverse_schema_bundles_dir: String,
    #[serde(default)]
    pub require_cookies: bool,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub aes_key_hex: String,
    #[serde(default)]
    pub aes_iv_hex: String,
    /// Optional master-payload key/IV pair; empty values use the API cipher.
    #[serde(default)]
    pub master_aes_key_hex: String,
    #[serde(default)]
    pub master_aes_iv_hex: String,
    #[serde(default)]
    pub enable_master_updater: bool,
    #[serde(default)]
    pub master_updater_cron: String,
    /// Deprecated and ignored: the polling AppHash updater was removed. App
    /// identity is pushed to `POST /internal/app-identity` instead (by the
    /// registry or an operator's refresh script).
    #[serde(default)]
    pub enable_app_hash_updater: bool,
    /// Deprecated and ignored (see `enable_app_hash_updater`).
    #[serde(default)]
    pub app_hash_updater_cron: String,
    /// Remote nodes that can serve this region's game API calls. A region with
    /// upstreams but `enabled: false` (no local accounts) is served remote-only.
    #[serde(default)]
    pub upstreams: Vec<UpstreamConfig>,
    /// Priority of the local client among this region's targets (lower = tried
    /// first). Only meaningful when `upstreams` is non-empty.
    #[serde(default)]
    pub local_priority: i32,
    /// Egress routes for this region's game API traffic, in preference order.
    /// Empty (the default) keeps the single node-wide route (top-level
    /// `proxy`) and disables egress failover.
    #[serde(default)]
    pub egress: Vec<EgressConfig>,
    #[serde(default)]
    pub egress_failback: EgressFailback,
    /// The region's relogin budget (on by default; see [`LoginRateConfig`]).
    #[serde(default)]
    pub login_rate: LoginRateConfig,
    #[serde(default)]
    pub account_sync: AccountSyncConfig,
    #[serde(default)]
    pub master_sync: MasterSyncConfig,
    #[serde(default)]
    pub master_remote_source: MasterRemoteSourceConfig,
    /// Cache windows for this region's cached read endpoints.
    #[serde(default)]
    pub cache_ttls: CacheTtlConfig,
    /// Opt-in escape hatch, off by default for every region: store and send
    /// this region's appVersion as `major.minor.0` (the version file, the
    /// login headers, synced and pushed app identities, and the registry's
    /// app identity). The pushed app identity is the package manifest's
    /// `versionName`, which is the version the server accepts, so real patch
    /// releases (e.g. 5.2.1) must be kept; turn this on only if a region's
    /// pushed appVersion is ever ahead of what its login endpoint accepts.
    #[serde(default)]
    pub pin_app_version_patch_to_zero: bool,
    /// After a complete master dump (producer) or bundle pull (syncer),
    /// delete `master_dir/*.json` files that dump did not produce, so tables
    /// dropped upstream leave the git mirror and the registry manifest.
    #[serde(default = "default_true")]
    pub prune_stale: bool,
    /// Mass-deletion guard for `prune_stale`: nothing is pruned when the dump
    /// produced fewer than this fraction of the `*.json` files present.
    #[serde(default = "default_prune_min_ratio")]
    pub prune_min_ratio: f64,
    /// Mass-deletion guard for `prune_stale`: nothing is pruned when one run
    /// would delete more than this many files.
    #[serde(default = "default_prune_max_files")]
    pub prune_max_files: usize,
    /// Table names (`events` or `events.json`) never pruned, on top of the
    /// built-in list of tables consumers require.
    #[serde(default)]
    pub prune_protect: Vec<String>,
    /// Producer only: where the tables missing from the last complete dump
    /// are remembered (a file is deleted only when two consecutive complete
    /// dumps miss it). Empty uses `./Data/prune/<region>.json`. Keep it out of
    /// any git worktree.
    #[serde(default)]
    pub prune_pending_path: String,
}

impl ServerConfig {
    /// A standby region: its accounts are pushed here by the master
    /// (`account_sync.receive`). It logs in only for its own router's local
    /// fallback, never for a peer (`api::internal` refuses relays for it).
    ///
    /// A region on an external `account_provider` is never a standby: it
    /// logs in with the provider's sessions like a master, pushes are
    /// refused and `account_sync.receive` has no effect there.
    pub fn is_standby(&self) -> bool {
        self.account_sync.receive && matches!(self.account_provider, AccountProviderConfig::Local)
    }
}

/// `pin_app_version_patch_to_zero` of `region` in `servers`; off when the
/// region has no section.
pub fn pins_app_version_patch_to_zero(
    servers: &HashMap<ServerRegion, ServerConfig>,
    region: ServerRegion,
) -> bool {
    servers
        .get(&region)
        .is_some_and(|server| server.pin_app_version_patch_to_zero)
}

pub const DEFAULT_PRUNE_MIN_RATIO: f64 = 0.75;

fn default_prune_min_ratio() -> f64 {
    DEFAULT_PRUNE_MIN_RATIO
}

pub const DEFAULT_PRUNE_MAX_FILES: usize = 10;

fn default_prune_max_files() -> usize {
    DEFAULT_PRUNE_MAX_FILES
}

/// Settings for the `master_registry` binary (the master data manager): a
/// headless node that pulls each region's master from its owner node
/// (`servers.<region>.master_sync`), owns git push and DB ingest, publishes a
/// manifest per region and fans out update notices.
#[derive(Debug, Clone, Deserialize)]
pub struct RegistryConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_registry_port")]
    pub port: u16,
    /// Bearer token for mutating endpoints and owner webhooks. Empty disables
    /// them (reads stay open, they are served on the internal network).
    #[serde(default)]
    pub token: String,
    /// Directory for manifests, publish history and app-identity overrides.
    #[serde(default = "default_registry_state_dir")]
    pub state_dir: String,
    /// Database for the registry state (manifests, snapshots, publish history,
    /// app-identity overrides, music_metas pointers), e.g. a PostgreSQL DSN.
    /// Empty keeps the JSON files under `state_dir`. On first start with an
    /// empty database the files are imported (and left in place). music_metas
    /// blobs stay under `state_dir` either way.
    #[serde(default)]
    pub state_dsn: String,
    /// Where the registry serves master file content from: `fs` (default) reads
    /// the region's master directory (the git worktree), `pg` keeps every
    /// published file content-addressed and zstd-compressed in the state
    /// database (`registry_blobs`), so `blob/{sha256}` also serves files of
    /// retained snapshots and `files/`/`bundle` always match `current`.
    /// `pg` requires `state_dsn`.
    #[serde(default)]
    pub blob_store: BlobStoreKind,
    /// `blob_store: pg` only: an unreferenced blob (in no region's current or
    /// retained snapshot manifest) is deleted once it has not been referenced
    /// by a publish for this many seconds (at least 300; smaller values are
    /// raised with a warning).
    #[serde(default = "default_blob_gc_grace_secs")]
    pub blob_gc_grace_secs: u64,
    /// Peers to notify (`POST <url>/internal/master-updated`) after a region
    /// is published.
    #[serde(default)]
    pub subscribers: Vec<MasterSyncPeer>,
    /// The music_metas feed the registry maintains for its consumers.
    #[serde(default)]
    pub music_metas: MusicMetasConfig,
    /// Account nodes that must learn a new app identity: `PUT /v1/app/{region}`
    /// on the registry pushes it to each one's `POST /internal/app-identity`.
    #[serde(default)]
    pub account_nodes: Vec<MasterSyncPeer>,
}

/// Periodic pull of the regional `music_metas*.json` files (see
/// `registry::metas`). Enabled by default with the community upstream.
#[derive(Debug, Clone, Deserialize)]
pub struct MusicMetasConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 6-field cron for the upstream check; every 30 minutes by default.
    #[serde(default = "default_music_metas_cron")]
    pub cron: String,
    /// Inject the synthetic omakase rows (music_id 10000) consumers expect.
    #[serde(default = "default_true")]
    pub inject_omakase: bool,
    /// Per-region upstream URL overrides; an empty string disables a region.
    #[serde(default)]
    pub sources: HashMap<ServerRegion, String>,
    /// Proxy override for the music_metas fetch. Absent inherits the top-level
    /// `proxy`; an empty string forces a direct connection. A node that needs a
    /// proxy only for git (CN08 reaches github.com unreliably but sekai-data
    /// directly) sets this to `''` so a dead proxy node cannot take the metas
    /// feed down with it.
    #[serde(default)]
    pub proxy: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_music_metas_cron() -> String {
    "0 */30 * * * *".to_string()
}

impl Default for MusicMetasConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cron: default_music_metas_cron(),
            inject_omakase: true,
            sources: HashMap::new(),
            proxy: None,
        }
    }
}

/// Registry master file content store (`registry.blob_store`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlobStoreKind {
    /// The region's master directory on disk.
    #[default]
    Fs,
    /// The `registry_blobs` table of the registry state database.
    Pg,
}

fn default_blob_gc_grace_secs() -> u64 {
    86_400
}

fn default_registry_port() -> u16 {
    9998
}

fn default_registry_state_dir() -> String {
    "./Data/registry".to_string()
}

impl Default for RegistryConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_registry_port(),
            token: String::new(),
            state_dir: default_registry_state_dir(),
            state_dsn: String::new(),
            blob_store: BlobStoreKind::default(),
            blob_gc_grace_secs: default_blob_gc_grace_secs(),
            subscribers: Vec::new(),
            music_metas: MusicMetasConfig::default(),
            account_nodes: Vec::new(),
        }
    }
}

/// Where `master_ingest` reads master data from (`ingest.source`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IngestSourceKind {
    /// The registry's HTTP surface at `registry_url` (it must run
    /// `blob_store: pg`).
    #[default]
    Registry,
    /// This node's master directories: `servers.<region>.master_dir` and
    /// `version_path` of the same config file, for every region a target
    /// ingests (a single node without a registry).
    Local,
}

/// Settings for the `master_ingest` binary: registry-driven ingest of master
/// data into one or more databases (see
/// `docs/master-registry-storage-and-ingest.md`, part B). Reads the
/// registry's HTTP surface (it must run `blob_store: pg`), or with
/// `source: local` this node's master directories.
#[derive(Debug, Clone, Deserialize)]
pub struct IngestConfig {
    /// `registry` (default) or `local`.
    #[serde(default)]
    pub source: IngestSourceKind,
    /// Base URL of the master registry, e.g. `http://127.0.0.1:9998`.
    /// Required with `source: registry`, unused with `local`.
    #[serde(default)]
    pub registry_url: String,
    /// Listen address for the webhook, allow-shrink and health endpoints.
    #[serde(default = "default_ingest_listen")]
    pub listen: String,
    /// Bearer token required on `POST /internal/master-updated` (the
    /// registry's `subscribers[].token`) and on allow-shrink. Empty disables
    /// both endpoints (404); reconciliation still runs.
    #[serde(default)]
    pub webhook_token: String,
    /// 6-field cron: compare every target with the registry's `current`.
    /// Empty disables the timer (startup and webhooks still reconcile).
    #[serde(default = "default_reconcile_cron")]
    pub reconcile_cron: String,
    /// Regions reconciled (files parsed) at once: the memory knob.
    #[serde(default = "default_parse_concurrency")]
    pub parse_concurrency: usize,
    /// A target run that would rewrite more than this many tables is staged
    /// per table (first full ingest) instead of one region transaction.
    #[serde(default = "default_stage_tables")]
    pub stage_tables: usize,
    /// Same, by the total size of the changed JSON files in bytes.
    #[serde(default = "default_stage_bytes")]
    pub stage_bytes: u64,
    #[serde(default)]
    pub targets: Vec<IngestTargetConfig>,
}

/// `tables:` of an ingest target: `all` or an allow-list.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum TableSelection {
    /// The literal `all` (any other string is rejected at startup).
    Keyword(String),
    List(Vec<String>),
}

impl Default for TableSelection {
    fn default() -> Self {
        TableSelection::Keyword("all".to_string())
    }
}

/// A table-shrink override: `tables` of `content_hash` may lose more rows
/// than `min_ratio` allows.
#[derive(Debug, Clone, Deserialize)]
pub struct AllowShrinkConfig {
    pub content_hash: String,
    #[serde(default)]
    pub tables: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IngestTargetConfig {
    /// Key of this target's state rows in its database; never reuse or rename.
    pub name: String,
    /// The target database (or `dsn_env` / `dsn_file`); empty refuses to start.
    #[serde(default)]
    pub dsn: String,
    #[serde(default = "default_ingest_regions")]
    pub regions: Vec<ServerRegion>,
    /// `all` or a list of table names / file stems.
    #[serde(default)]
    pub tables: TableSelection,
    /// Typed column map (`schema_info.json` layout).
    #[serde(default = "default_ingest_schema")]
    pub schema: String,
    /// Keep every original row in `master_raw` (unknown keys included).
    #[serde(default)]
    pub raw: bool,
    /// Tables that must hold rows for the region after every run and are
    /// never cleared as removed. `default` is the prune protect list.
    #[serde(default = "default_required_tables")]
    pub required_tables: TableSelection,
    /// A changed file must keep at least this fraction of its previous rows.
    #[serde(default = "default_ingest_min_ratio")]
    pub min_ratio: f64,
    #[serde(default = "default_ingest_max_connections")]
    pub max_connections: u32,
    /// Create missing typed tables from the schema (otherwise the target
    /// fails its check).
    #[serde(default)]
    pub create_tables: bool,
    #[serde(default)]
    pub allow_shrink: Vec<AllowShrinkConfig>,
    /// `statement_timeout` of the target's ingest sessions, in seconds
    /// (unset or 0: the server's setting).
    #[serde(default)]
    pub statement_timeout_secs: Option<u64>,
    /// `idle_in_transaction_session_timeout` of the target's ingest
    /// sessions, in seconds (unset or 0: the server's setting). A file's
    /// transaction waits for the file to be fetched and parsed, and a
    /// one-transaction run for every file, so keep it generous.
    #[serde(default)]
    pub idle_in_transaction_timeout_secs: Option<u64>,
}

fn default_ingest_listen() -> String {
    "127.0.0.1:9997".to_string()
}
fn default_reconcile_cron() -> String {
    "0 */5 * * * *".to_string()
}
fn default_parse_concurrency() -> usize {
    2
}
fn default_stage_tables() -> usize {
    25
}
fn default_stage_bytes() -> u64 {
    50 * 1024 * 1024
}
fn default_ingest_regions() -> Vec<ServerRegion> {
    ServerRegion::ALL.to_vec()
}
fn default_ingest_schema() -> String {
    "schema_info.json".to_string()
}
fn default_required_tables() -> TableSelection {
    TableSelection::Keyword("default".to_string())
}
fn default_ingest_min_ratio() -> f64 {
    0.5
}
fn default_ingest_max_connections() -> u32 {
    4
}

/// Deprecated and ignored: kept only so existing config files still parse.
#[derive(Debug, Clone, Deserialize)]
pub struct AppHashSource {
    #[serde(rename = "type")]
    pub source_type: String,
    #[serde(default)]
    pub dir: String,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AssetUpdaterInfo {
    pub url: String,
    #[serde(default)]
    pub authorization: String,
    /// Regions this server accepts (lowercase names, e.g. `[jp, en, cn]`).
    /// Empty means every region.
    #[serde(default)]
    pub regions: Vec<ServerRegion>,
}

impl AssetUpdaterInfo {
    pub fn accepts(&self, region: ServerRegion) -> bool {
        self.regions.is_empty() || self.regions.contains(&region)
    }
}

/// The `egress_relay` role (see `relay`): a CONNECT-only tunnel that lends
/// this node's IP to an account node's `servers.<region>.egress` route.
#[derive(Debug, Clone, Deserialize)]
pub struct EgressRelayConfig {
    /// Listen address. Bind the node's private (VPN) address, never 0.0.0.0.
    pub listen: String,
    /// Shared secret. The account node carries it as the password of the
    /// route URL: `http://relay:<token>@<listen>`. Required (or `token_env` /
    /// `token_file`); empty refuses to start.
    #[serde(default)]
    pub token: String,
    /// Hosts a tunnel may target, i.e. the regions' game API hosts. An entry
    /// without a port means port 443.
    #[serde(default)]
    pub allow_hosts: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// Refuse to start when the startup checks (`Config::validate`) find a
    /// problem. Off (default): every problem is logged as a warning and the
    /// binary starts as before.
    #[serde(default)]
    pub strict_config: bool,
    #[serde(default)]
    pub proxy: String,
    #[serde(default)]
    pub jp_sekai_cookie_url: String,
    #[serde(default)]
    pub git: GitConfig,
    #[serde(default)]
    pub redis: RedisConfig,
    pub backend: BackendConfig,
    /// How the public API authenticates callers (`docs/auth.md`). Absent:
    /// as before this setting (see [`AuthConfig`]).
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub database: DatabaseConfig,
    #[serde(default)]
    pub master_database: DatabaseConfig,
    #[serde(default)]
    pub apphash_sources: Vec<AppHashSource>,
    #[serde(default)]
    pub asset_updater_servers: Vec<AssetUpdaterInfo>,
    #[serde(default)]
    pub servers: HashMap<ServerRegion, ServerConfig>,
    #[serde(default)]
    pub registry: RegistryConfig,
    /// The `master_ingest` role; absent unless that binary runs on this file.
    #[serde(default)]
    pub ingest: Option<IngestConfig>,
    /// The `egress_relay` role; absent unless that binary runs on this file.
    #[serde(default)]
    pub egress_relay: Option<EgressRelayConfig>,
}

impl Default for RedisConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "localhost".to_string(),
            port: 6379,
            password: "".to_string(),
        }
    }
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            username: "".to_string(),
            email: "".to_string(),
            password: "".to_string(),
            sign_commits: false,
            signing_format: GitSigningFormat::default(),
            signing_key: "".to_string(),
            signing_program: "".to_string(),
            proxy: None,
        }
    }
}

impl Config {
    /// Settings from the removed polling AppHash updater that are still
    /// present in the file; each is ignored and worth a startup warning.
    pub fn deprecated_app_hash_settings(&self) -> Vec<String> {
        let mut found = Vec::new();
        if !self.apphash_sources.is_empty() {
            found.push("apphash_sources".to_string());
        }
        let mut regions: Vec<_> = self.servers.iter().collect();
        regions.sort_by_key(|(r, _)| **r);
        for (region, server) in regions {
            let region = region.as_str();
            if server.enable_app_hash_updater {
                found.push(format!("servers.{region}.enable_app_hash_updater"));
            }
            if !server.app_hash_updater_cron.trim().is_empty() {
                found.push(format!("servers.{region}.app_hash_updater_cron"));
            }
        }
        found
    }

    /// Peer entries that send game calls to a node this node pushes the
    /// same region's accounts to (`account_sync.peers`): a standby refuses
    /// them (`api::internal`), so a master must never forward to its
    /// standby. Each is worth a startup warning. URLs are compared without
    /// a trailing `/` and case-insensitively.
    pub fn forwarding_to_standby(&self) -> Vec<String> {
        fn normalize(url: &str) -> String {
            url.trim().trim_end_matches('/').to_ascii_lowercase()
        }
        let mut found = Vec::new();
        let mut regions: Vec<_> = self.servers.iter().collect();
        regions.sort_by_key(|(r, _)| **r);
        for (region, server) in regions {
            let standbys: Vec<String> = server
                .account_sync
                .peers
                .iter()
                .map(|peer| normalize(&peer.url))
                .filter(|url| !url.is_empty())
                .collect();
            let is_standby = |url: &str| standbys.contains(&normalize(url));
            let region = region.as_str();
            for (position, upstream) in server.upstreams.iter().enumerate() {
                if is_standby(&upstream.url) {
                    let name = if upstream.name.is_empty() {
                        format!("upstream{}", position + 1)
                    } else {
                        upstream.name.clone()
                    };
                    found.push(format!("servers.{region}.upstreams '{name}'"));
                }
            }
            if is_standby(&server.master_remote_source.url) {
                found.push(format!("servers.{region}.master_remote_source"));
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shipped template must keep parsing into `Config` with the values
    /// it documents: operators copy it, so a renamed key or changed type in
    /// the structs breaks them first.
    #[test]
    fn example_config_parses_into_config() {
        let config: Config = serde_yaml::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/haruki-sekai-configs.example.yaml"
        )))
        .unwrap();
        assert!(config.proxy.is_empty());
        assert!(!config.git.enabled);
        assert!(config.redis.enabled);
        assert_eq!(
            (config.redis.host.as_str(), config.redis.port),
            ("127.0.0.1", 6379)
        );
        assert_eq!(
            (config.backend.host.as_str(), config.backend.port),
            ("0.0.0.0", 9999)
        );
        assert!(config.backend.internal_token.is_empty());
        assert!(config.backend.sekai_user_jwt_signing_key.is_empty());
        assert!(config.database.enabled);
        assert!(!config.master_database.enabled);
        assert_eq!(config.master_database.ingest_concurrency, 2);
        assert_eq!(config.registry.port, 9998);
        assert_eq!(config.registry.blob_store, BlobStoreKind::Fs);
        assert_eq!(config.registry.blob_gc_grace_secs, 86400);
        assert!(config.registry.music_metas.enabled);
        let ingest = config.ingest.as_ref().expect("ingest section");
        assert_eq!(ingest.registry_url, "http://127.0.0.1:9998");
        assert_eq!(ingest.targets.len(), 1);
        assert_eq!(ingest.targets[0].name, "main");
        assert_eq!(ingest.targets[0].regions.len(), 5);
        crate::ingest::validate(ingest).unwrap();
        assert!(config.egress_relay.is_none());
        assert_eq!(config.asset_updater_servers.len(), 1);
        assert!(config.deprecated_app_hash_settings().is_empty());

        let mut regions: Vec<&str> = config.servers.keys().map(|r| r.as_str()).collect();
        regions.sort_unstable();
        assert_eq!(regions, ["cn", "en", "jp", "kr", "tw"]);
        for (region, server) in &config.servers {
            assert!(!server.enabled, "{}", region.as_str());
            assert!(server.enable_master_updater, "{}", region.as_str());
            assert_eq!(server.master_updater_cron, "7 * * * * *");
            assert!(server.upstreams.is_empty());
            assert!(!server.pin_app_version_patch_to_zero);
        }
        let jp = &config.servers[&ServerRegion::Jp];
        assert!(jp.require_cookies);
        assert!(jp.prune_stale);
        assert_eq!((jp.prune_min_ratio, jp.prune_max_files), (0.75, 10));
        // Every Nuverse region on the bundle its 6.4 data needs (a 6.0.0
        // bundle silently mislabels int-keyed tables such as gachas).
        for region in [ServerRegion::Tw, ServerRegion::Kr, ServerRegion::Cn] {
            assert_eq!(
                config.servers[&region].nuverse_schema_bundle_path,
                "Data/structures/6.4.0/nuverse_schema_bundle.json"
            );
        }
    }

    /// Keys of the Go server are gone from the template, and a file that
    /// still carries them parses to the same `Config` as one without.
    #[test]
    fn go_era_keys_are_not_in_the_template_and_stay_ignored() {
        let template = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/haruki-sekai-configs.example.yaml"
        ));
        const GO_ERA: [&str; 10] = [
            "ssl",
            "ssl_cert",
            "ssl_key",
            "main_log_file",
            "access_log",
            "access_log_path",
            "enable_trust_proxy",
            "trusted_proxies",
            "proxy_header",
            "driver",
        ];
        for line in template.lines() {
            let key = line.trim_start().split(':').next().unwrap_or_default();
            assert!(
                line.trim_start().starts_with('#') || !GO_ERA.contains(&key),
                "{line}"
            );
        }
        let legacy: Config = serde_yaml::from_str(
            r#"
backend:
  port: 9998
  ssl: false
  ssl_cert: ""
  ssl_key: ""
  main_log_file: "./main.log"
  access_log: "${time} ${ip}\n"
  access_log_path: "./access.log"
  enable_trust_proxy: true
  trusted_proxies: ["127.0.0.0/8"]
  proxy_header: "X-Forwarded-For"
database:
  enabled: true
  driver: "postgres"
  dsn: "postgres://u:p@h/d"
master_database:
  driver: "postgres"
"#,
        )
        .unwrap();
        assert_eq!(legacy.backend.port, 9998);
        assert!(legacy.database.enabled);
        assert_eq!(legacy.database.dsn, "postgres://u:p@h/d");
        assert!(!legacy.master_database.enabled);
    }

    #[test]
    fn partial_yaml_sections_receive_documented_defaults() {
        let config: Config = serde_yaml::from_str(
            r#"
backend: {}
redis: {}
database: {}
git: {}
servers:
  jp:
    upstreams:
      - url: https://upstream.example
  cn: {}
"#,
        )
        .unwrap();

        assert_eq!(config.backend.host, "0.0.0.0");
        assert_eq!(config.backend.port, 9999);
        assert_eq!(config.backend.log_level, "info");
        assert_eq!(config.redis.host, "localhost");
        assert_eq!(config.redis.port, 6379);
        assert_eq!(config.database.max_connections, 10);
        assert!(!config.git.enabled);
        assert_eq!(config.git.signing_format, GitSigningFormat::Gpg);

        let jp = &config.servers[&ServerRegion::Jp];
        assert_eq!(jp.upstreams[0].priority, 10);
        assert_eq!(
            jp.nuverse_schema_bundle_path,
            "Data/structures/nuverse_schema_bundle.json"
        );
        assert_eq!(config.servers[&ServerRegion::Cn].local_priority, 0);
        assert!(jp.egress.is_empty());
        assert_eq!(jp.egress_failback, EgressFailback::Auto);
        assert_eq!(
            (jp.login_rate.burst, jp.login_rate.per_minute),
            (0, DEFAULT_LOGIN_RATE_PER_MINUTE)
        );
    }

    #[test]
    fn login_rate_takes_a_burst_and_a_refill_or_turns_off() {
        let server: ServerConfig =
            serde_yaml::from_str("login_rate: {burst: 4, per_minute: 1.5}").unwrap();
        assert_eq!(
            (server.login_rate.burst, server.login_rate.per_minute),
            (4, 1.5)
        );
        let partial: ServerConfig = serde_yaml::from_str("login_rate: {burst: 3}").unwrap();
        assert_eq!(partial.login_rate.per_minute, DEFAULT_LOGIN_RATE_PER_MINUTE);
        let off: ServerConfig = serde_yaml::from_str("login_rate: {per_minute: 0}").unwrap();
        assert_eq!((off.login_rate.burst, off.login_rate.per_minute), (0, 0.0));
        // Only an exact 0 turns it off: a typo or `.inf` meant as unlimited
        // is a startup error, not a silent off switch.
        for bad in ["-6", "-0.5", ".inf", "-.inf", ".nan"] {
            let error =
                serde_yaml::from_str::<ServerConfig>(&format!("login_rate: {{per_minute: {bad}}}"))
                    .err()
                    .unwrap_or_else(|| panic!("{bad} must be refused"));
            assert!(
                error.to_string().contains("login_rate.per_minute"),
                "{bad}: {error}"
            );
        }
    }

    // `url` follows the proxy-override convention used elsewhere in the
    // config: absent inherits the node-wide proxy, empty means direct.
    #[test]
    fn egress_routes_distinguish_inherited_direct_and_proxied() {
        let server: ServerConfig = serde_yaml::from_str(
            r#"
egress:
  - name: here
    url: ""
  - name: relay
    url: http://relay.example:7890
  - name: inherited
egress_failback: manual
"#,
        )
        .unwrap();
        assert_eq!(server.egress[0].url.as_deref(), Some(""));
        assert_eq!(
            server.egress[1].url.as_deref(),
            Some("http://relay.example:7890")
        );
        assert_eq!(server.egress[2].url, None);
        assert_eq!(server.egress[2].name, "inherited");
        assert_eq!(server.egress_failback, EgressFailback::Manual);
    }

    #[test]
    fn nuverse_account_provider_supports_default_local_explicit_local_and_external() {
        let config: Config = serde_yaml::from_str(
            r#"
backend: {}
servers:
  tw: {account_dir: tw-accounts}
  kr:
    account_dir: kr-accounts
    account_provider: {kind: local}
  cn:
    account_provider:
      kind: external
      base_url: https://provider.example
      group: sekai-api
      token_env: CN_PROJECT_TOKEN
      account_keys: [cn-account]
"#,
        )
        .unwrap();
        for region in [ServerRegion::Tw, ServerRegion::Kr] {
            assert!(matches!(
                config.servers[&region].account_provider,
                AccountProviderConfig::Local
            ));
        }
        let AccountProviderConfig::External(provider) =
            &config.servers[&ServerRegion::Cn].account_provider
        else {
            panic!("expected external CN account provider");
        };
        assert_eq!(provider.account_keys, ["cn-account"]);
        assert_eq!(provider.token_env, "CN_PROJECT_TOKEN");
    }

    #[test]
    fn absent_optional_sections_use_struct_defaults() {
        let config: Config = serde_yaml::from_str("backend: {}\n").unwrap();

        assert!(!config.redis.enabled);
        assert_eq!(config.redis.password, "");
        assert!(!config.database.enabled);
        assert_eq!(config.database.dsn, "");
        assert_eq!(config.master_database.max_connections, 10);
        assert_eq!(config.master_database.ingest_concurrency, 2);
        assert_eq!(config.registry.port, 9998);
        assert_eq!(config.registry.state_dir, "./Data/registry");
        assert_eq!(config.registry.blob_store, BlobStoreKind::Fs);
        assert_eq!(config.registry.blob_gc_grace_secs, 86_400);
        assert!(config.registry.token.is_empty());
        assert!(config.registry.music_metas.enabled);
        assert!(config.registry.account_nodes.is_empty());
        assert!(config.deprecated_app_hash_settings().is_empty());
        assert!(config.registry.music_metas.inject_omakase);
        assert_eq!(config.registry.music_metas.cron, "0 */30 * * * *");
        assert_eq!(config.git.username, "");
        assert!(!config.git.sign_commits);
        assert!(config.servers.is_empty());
        assert!(config.ingest.is_none());
    }

    #[test]
    fn ingest_section_defaults() {
        let config: Config = serde_yaml::from_str(
            r#"
backend: {}
ingest:
  registry_url: "http://127.0.0.1:9998"
  targets:
    - name: main
      dsn: "postgres://x/y"
    - name: subset
      dsn: "postgres://x/z"
      regions: [jp]
      tables: [cards, events]
      required_tables: [cards]
      raw: true
      allow_shrink:
        - content_hash: "abc"
          tables: [cards]
"#,
        )
        .unwrap();
        let ingest = config.ingest.unwrap();
        assert_eq!(ingest.listen, "127.0.0.1:9997");
        assert!(ingest.webhook_token.is_empty());
        assert_eq!(ingest.reconcile_cron, "0 */5 * * * *");
        assert_eq!(ingest.parse_concurrency, 2);
        assert_eq!(ingest.stage_tables, 25);
        assert_eq!(ingest.stage_bytes, 50 * 1024 * 1024);
        let main = &ingest.targets[0];
        assert_eq!(main.regions.len(), 5);
        assert_eq!(main.tables, TableSelection::Keyword("all".into()));
        assert_eq!(
            main.required_tables,
            TableSelection::Keyword("default".into())
        );
        assert_eq!(main.schema, "schema_info.json");
        assert!(!main.raw && !main.create_tables);
        assert_eq!(main.min_ratio, 0.5);
        assert_eq!(main.max_connections, 4);
        let subset = &ingest.targets[1];
        assert_eq!(subset.regions, vec![ServerRegion::Jp]);
        assert_eq!(
            subset.tables,
            TableSelection::List(vec!["cards".into(), "events".into()])
        );
        assert_eq!(subset.allow_shrink[0].tables, vec!["cards".to_string()]);
    }

    #[test]
    fn git_signing_format_accepts_supported_names() {
        #[derive(Deserialize)]
        struct Wrapper {
            format: GitSigningFormat,
        }

        for (yaml, expected) in [
            ("format: gpg", GitSigningFormat::Gpg),
            ("format: openpgp", GitSigningFormat::Gpg),
            ("format: ssh", GitSigningFormat::Ssh),
        ] {
            let parsed: Wrapper = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(parsed.format, expected);
        }
    }

    #[test]
    fn internal_listen_is_optional() {
        let config: Config = serde_yaml::from_str("backend: {}").unwrap();
        assert_eq!(config.backend.internal_listen(), None);
        let config: Config = serde_yaml::from_str("backend: {internal_listen: '  '}").unwrap();
        assert_eq!(config.backend.internal_listen(), None, "blank is unset");
        let config: Config =
            serde_yaml::from_str("backend: {internal_listen: ' 100.64.0.1:9990 '}").unwrap();
        assert_eq!(config.backend.internal_listen(), Some("100.64.0.1:9990"));
    }

    #[test]
    fn listen_addrs_are_checked_before_startup() {
        let backend = |yaml: &str| -> BackendConfig { serde_yaml::from_str(yaml).unwrap() };
        let addr = |s: &str| -> SocketAddr { s.parse().unwrap() };

        assert_eq!(
            backend("{}").listen_addrs().unwrap(),
            (addr("0.0.0.0:9999"), None),
            "defaults, no internal listener"
        );
        assert_eq!(
            backend("{host: 127.0.0.1, port: 8080, internal_listen: ' 100.64.0.1:9990 '}")
                .listen_addrs()
                .unwrap(),
            (addr("127.0.0.1:8080"), Some(addr("100.64.0.1:9990")))
        );
        // Same port on another specific address, or another port on the
        // same address, are separate listeners.
        for ok in [
            "{host: 127.0.0.1, internal_listen: '100.64.0.1:9999'}",
            "{internal_listen: '0.0.0.0:9990'}",
            "{host: 127.0.0.1, internal_listen: '[::1]:9999'}",
            "{host: 127.0.0.1, port: 0, internal_listen: '127.0.0.1:0'}",
        ] {
            assert!(backend(ok).listen_addrs().is_ok(), "{ok}");
        }

        for (yaml, expected) in [
            ("{internal_listen: '100.64.0.1'}", "not an ip:port"),
            ("{internal_listen: 'tailnet:9990'}", "not an ip:port"),
            ("{internal_listen: '100.64.0.1:99999'}", "not an ip:port"),
            ("{host: 'not a host'}", "backend.host/port"),
            ("{internal_listen: '0.0.0.0:9999'}", "overlaps"),
            ("{internal_listen: '100.64.0.1:9999'}", "overlaps"),
            (
                "{host: 100.64.0.1, internal_listen: '0.0.0.0:9999'}",
                "overlaps",
            ),
            (
                "{host: '[::]', internal_listen: '100.64.0.1:9999'}",
                "overlaps",
            ),
            ("{host: '::'}", "backend.host/port"),
            (
                "{host: 127.0.0.1, internal_listen: '127.0.0.1:9999'}",
                "overlaps",
            ),
        ] {
            let err = backend(yaml).listen_addrs().unwrap_err().to_string();
            assert!(err.contains(expected), "{yaml}: {err}");
        }
    }

    #[test]
    fn internal_listen_is_reported_as_ignored_outside_the_api() {
        let backend = |yaml: &str| -> BackendConfig { serde_yaml::from_str(yaml).unwrap() };
        assert_eq!(
            backend("{}").internal_listen_ignored("master_registry"),
            None
        );
        let warning = backend("{internal_listen: '100.64.0.1:9990'}")
            .internal_listen_ignored("master_registry")
            .unwrap();
        assert!(warning.contains("100.64.0.1:9990"), "{warning}");
        assert!(warning.contains("haruki-sekai-api only"), "{warning}");
    }

    // A master whose router or remote-source producer points at the node it
    // pushes the region's accounts to would only ever be refused there.
    #[test]
    fn flags_a_master_that_forwards_to_its_standby() {
        let config: Config = serde_yaml::from_str(
            r#"
backend: {}
servers:
  cn:
    account_sync:
      peers:
        - url: "http://Standby:9999/"
    upstreams:
      - url: "http://other:9999"
        name: other
      - url: "http://standby:9999"
    master_remote_source:
      url: "http://standby:9999"
  jp:
    account_sync:
      peers:
        - url: "http://standby:9999"
    upstreams:
      - url: "http://master:9999"
        name: master
  kr:
    account_sync:
      receive: true
    upstreams:
      - url: "http://standby:9999"
"#,
        )
        .unwrap();
        assert_eq!(
            config.forwarding_to_standby(),
            [
                "servers.cn.upstreams 'upstream2'",
                "servers.cn.master_remote_source",
            ]
        );
        assert!(config.servers[&ServerRegion::Kr].is_standby());
        assert!(!config.servers[&ServerRegion::Cn].is_standby());
    }

    // `account_sync.receive` has no effect on a region with an external
    // account provider (it logs in like a master and refuses pushes), so
    // such a region is not a standby and serves peers normally.
    #[test]
    fn external_provider_region_is_never_a_standby() {
        let server: ServerConfig = serde_yaml::from_str(
            r#"
account_sync:
  receive: true
account_provider:
  kind: external
  base_url: "http://provider"
  group: g
  token_env: TOKEN
  account_keys: [a]
"#,
        )
        .unwrap();
        assert!(server.account_sync.receive);
        assert!(!server.is_standby());
        let server: ServerConfig = serde_yaml::from_str("{account_sync: {receive: true}}").unwrap();
        assert!(server.is_standby());
    }
}
