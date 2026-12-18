//! Startup checks across fields ([`Config::validate`]) and the startup report
//! every binary logs ([`ConfigFile::startup_check`]).
//!
//! A problem is a setting that is contradictory, unusable or silently
//! ignored. By default each one is logged as a warning and the binary starts
//! exactly as before; `strict_config: true` turns them into a startup error
//! (all of them listed at once). Keys no setting takes are only ever warned
//! about.

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use tracing::{info, warn};

use super::{
    AccountProviderConfig, BlobStoreKind, Config, ConfigFile, ExternalAccountProviderConfig,
    IngestSourceKind, MasterRole, ServeRole, ServerConfig, ServerRegion,
};

/// The binary a config is checked for: each reads different sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    /// `haruki-sekai-api`: `backend`, `database`, `servers` (serving and
    /// master roles), `asset_updater_servers`.
    Api,
    /// `master_registry`: `registry`, `servers` (master directories and
    /// syncs), `git`, `master_database`.
    Registry,
    /// `master_ingest`: `ingest`.
    Ingest,
    /// `egress_relay`: `egress_relay`.
    Relay,
}

impl Program {
    pub fn name(self) -> &'static str {
        match self {
            Program::Api => "haruki-sekai-api",
            Program::Registry => "master_registry",
            Program::Ingest => "master_ingest",
            Program::Relay => "egress_relay",
        }
    }
}

/// One config problem: the setting it is about and what is wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigProblem {
    /// Dotted path of the setting, e.g. `servers.jp.master_updater_cron`.
    pub path: String,
    pub message: String,
}

impl fmt::Display for ConfigProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

#[derive(Default)]
struct Problems(Vec<ConfigProblem>);

impl Problems {
    fn push(&mut self, path: impl Into<String>, message: impl Into<String>) {
        self.0.push(ConfigProblem {
            path: path.into(),
            message: message.into(),
        });
    }

    fn cron(&mut self, path: String, expr: &str) {
        if let Some(message) = cron_problem(expr) {
            self.push(path, message);
        }
    }

    /// A node-to-node URL that would send its bearer (or the relay token in
    /// its userinfo) in clear to a public address.
    fn private_url(&mut self, path: String, url: &str) {
        if let Some(host) = cleartext_public_host(url) {
            self.push(
                path,
                format!(
                    "sends its token in clear to the public address {host}: use a private \
                     (VPN) address or https"
                ),
            );
        }
    }
}

impl Config {
    /// Every problem `program` would run into with this config, in a stable
    /// order. Empty for a sound config.
    pub fn validate(&self, program: Program) -> Vec<ConfigProblem> {
        self.validate_for(program, false)
    }

    /// [`validate`](Self::validate) for a process that may run in a
    /// container. In one, the egress relay listening on the unspecified
    /// address (`0.0.0.0` / `::`) is the normal setup: the container
    /// runtime publishes the port, and that is where it must be bound to a
    /// private address, so it is not a problem of this config.
    pub fn validate_for(&self, program: Program, in_container: bool) -> Vec<ConfigProblem> {
        let mut problems = Problems::default();
        match program {
            Program::Api => {
                self.check_users_database(&mut problems);
                self.check_master_database(&mut problems);
                for (region, server) in self.sorted_servers() {
                    check_region_api(region, server, &mut problems);
                }
                for entry in self.forwarding_to_standby() {
                    problems.push(
                        entry,
                        "points at a node this node pushes the region's accounts to \
                         (account_sync.peers): a standby refuses game calls from peers, so this \
                         entry can only fail",
                    );
                }
            }
            Program::Registry => {
                self.check_master_database(&mut problems);
                self.check_registry(&mut problems);
                for (region, server) in self.sorted_servers() {
                    check_syncer(&base(region), server, &mut problems);
                }
            }
            Program::Ingest => self.check_ingest(&mut problems),
            Program::Relay => self.check_relay(in_container, &mut problems),
        }
        problems.0
    }

    fn sorted_servers(&self) -> Vec<(ServerRegion, &ServerConfig)> {
        let mut servers: Vec<_> = self.servers.iter().map(|(r, s)| (*r, s)).collect();
        servers.sort_by_key(|(region, _)| *region);
        servers
    }

    /// The legacy auth switch: without `auth.simple_jwt.enabled`, simple
    /// JWT needs both the users database and a signing key; with only one of
    /// them it stays off (open mode unless Hydra is on). An explicit switch
    /// is checked by [`Config::auth_settings`] instead (a startup error).
    fn check_users_database(&self, problems: &mut Problems) {
        let database = &self.database;
        let has_key = !self.backend.sekai_user_jwt_signing_key.is_empty();
        if database.enabled && database.dsn.trim().is_empty() {
            problems.push(
                "database.dsn",
                "is empty while database.enabled is true: the users database cannot be reached \
                 and the API does not start",
            );
        }
        if self.auth.simple_jwt.enabled.is_some() {
            return;
        }
        let effect = if self.auth.hydra.enabled {
            "simple JWT (x-haruki-sekai-token) stays off; only Hydra tokens are accepted"
        } else {
            "the public API runs without authentication (open mode)"
        };
        if database.enabled && !has_key {
            problems.push(
                "backend.sekai_user_jwt_signing_key",
                format!("is empty while database.enabled is true: {effect}"),
            );
        }
        if !database.enabled && has_key {
            problems.push(
                "database.enabled",
                format!(
                    "is false while backend.sekai_user_jwt_signing_key is set: {effect}; enable \
                     the users database or drop the key"
                ),
            );
        }
    }

    fn check_master_database(&self, problems: &mut Problems) {
        if self.master_database.enabled && self.master_database.dsn.trim().is_empty() {
            problems.push(
                "master_database.dsn",
                "is empty while master_database.enabled is true",
            );
        }
    }

    fn check_registry(&self, problems: &mut Problems) {
        let registry = &self.registry;
        if registry.blob_store == BlobStoreKind::Pg && registry.state_dsn.trim().is_empty() {
            problems.push(
                "registry.blob_store",
                "pg requires registry.state_dsn (the blobs live in the state database)",
            );
        }
        if registry.music_metas.enabled {
            problems.cron(
                "registry.music_metas.cron".into(),
                &registry.music_metas.cron,
            );
        }
        for (i, peer) in registry.subscribers.iter().enumerate() {
            problems.private_url(format!("registry.subscribers.{i}.url"), &peer.url);
        }
        for (i, peer) in registry.account_nodes.iter().enumerate() {
            problems.private_url(format!("registry.account_nodes.{i}.url"), &peer.url);
        }
    }

    fn check_ingest(&self, problems: &mut Problems) {
        let Some(ingest) = &self.ingest else {
            problems.push(
                "ingest",
                "is missing: master_ingest has no registry or targets",
            );
            return;
        };
        // Trimmed, as the timer reads it: blank disables the timer.
        let cron = ingest.reconcile_cron.trim();
        if !cron.is_empty() {
            problems.cron("ingest.reconcile_cron".into(), cron);
        }
        match ingest.source {
            IngestSourceKind::Registry => {
                if ingest.registry_url.trim().is_empty() {
                    problems.push(
                        "ingest.registry_url",
                        "is empty: master_ingest refuses to start (or set ingest.source: local)",
                    );
                }
            }
            IngestSourceKind::Local => {
                if !ingest.registry_url.trim().is_empty() {
                    problems.push(
                        "ingest.registry_url",
                        "is ignored: ingest.source is local (the master directories are read)",
                    );
                }
                let mut regions: Vec<ServerRegion> = ingest
                    .targets
                    .iter()
                    .flat_map(|t| t.regions.iter().copied())
                    .collect();
                regions.sort();
                regions.dedup();
                for region in regions {
                    let server = self.servers.get(&region);
                    let master_dir = server.map(|s| s.master_dir.as_str()).unwrap_or("");
                    let version_path = server.map(|s| s.version_path.as_str()).unwrap_or("");
                    if master_dir.trim().is_empty() {
                        problems.push(
                            format!("{}.master_dir", base(region)),
                            "is not set: ingest.source local reads the region's master files \
                             from it, master_ingest refuses to start",
                        );
                    }
                    if version_path.trim().is_empty() {
                        problems.push(
                            format!("{}.version_path", base(region)),
                            "is not set: ingest.source local reads the region's versions from \
                             it and waits while a master file is newer, master_ingest refuses \
                             to start",
                        );
                    }
                }
            }
        }
    }

    /// The start-up reminder for a relay that listens on the unspecified
    /// address inside a container, where the port mapping decides who can
    /// reach it.
    fn relay_container_reminder(&self, in_container: bool) -> Option<String> {
        let addr = self
            .egress_relay
            .as_ref()?
            .listen
            .trim()
            .parse::<SocketAddr>()
            .ok()
            .filter(|addr| in_container && addr.ip().is_unspecified())?;
        Some(format!(
            "egress_relay listens on {addr} inside a container: publish its port on a private \
             (VPN) address only, for example <private ip>:{port}:{port}",
            port = addr.port()
        ))
    }

    fn check_relay(&self, in_container: bool, problems: &mut Problems) {
        let Some(relay) = &self.egress_relay else {
            problems.push(
                "egress_relay",
                "is missing: egress_relay has no listen address",
            );
            return;
        };
        match relay.listen.trim().parse::<SocketAddr>() {
            Err(e) => problems.push(
                "egress_relay.listen",
                format!("'{}' is not an ip:port address: {e}", relay.listen),
            ),
            Ok(addr) if in_container && addr.ip().is_unspecified() => {}
            Ok(addr) if !is_private_ip(addr.ip()) => problems.push(
                "egress_relay.listen",
                format!(
                    "binds {}, not a private (VPN) address: the relay must be reachable only \
                     over the private network",
                    addr.ip()
                ),
            ),
            Ok(_) => {}
        }
        if relay.token.is_empty() {
            problems.push("egress_relay.token", "is empty: the relay refuses to start");
        }
        if relay.allow_hosts.is_empty() {
            problems.push(
                "egress_relay.allow_hosts",
                "is empty: the relay refuses to start",
            );
        }
    }
}

fn base(region: ServerRegion) -> String {
    format!("servers.{}", region.as_str())
}

fn check_region_api(region: ServerRegion, server: &ServerConfig, problems: &mut Problems) {
    let base = base(region);
    let roles = server.roles();
    if let Some(declared) = server.serve.filter(|d| *d != roles.serve) {
        problems.push(
            format!("{base}.serve"),
            format!(
                "declared {declared}, but the other settings make this region {}, which is \
                 how it runs: {}",
                roles.serve,
                serve_needs(declared)
            ),
        );
    }
    if let Some(declared) = server.master.filter(|d| *d != roles.master) {
        problems.push(
            format!("{base}.master"),
            format!(
                "declared {declared}, but the other settings make this region {}, which is \
                 how it runs: {}",
                roles.master,
                master_needs(declared)
            ),
        );
    }

    let producer = server.runs_local_producer() || server.runs_remote_producer();
    if roles.serve == ServeRole::Standby && server.runs_local_producer() {
        problems.push(
            format!("{base}.enable_master_updater"),
            "is on for a standby region: every producer run logs in with the accounts the \
             master pushed; leave master production to the owner",
        );
    }
    if producer && server.runs_syncer() {
        problems.push(
            format!("{base}.master_sync.source_url"),
            "is set on a region that also produces master data (enable_master_updater): a \
             region either produces or pulls from its owner, not both",
        );
    }
    if producer {
        problems.cron(
            format!("{base}.master_updater_cron"),
            &server.master_updater_cron,
        );
        for (field, value) in [
            ("master_dir", &server.master_dir),
            ("version_path", &server.version_path),
        ] {
            if value.is_empty() {
                problems.push(
                    format!("{base}.{field}"),
                    "is empty on a region that produces master data",
                );
            }
        }
    }
    check_syncer(&base, server, problems);

    if roles.serve == ServeRole::Standby {
        if !server
            .upstreams
            .iter()
            .any(|upstream| upstream.priority < server.local_priority)
        {
            problems.push(
                format!("{base}.upstreams"),
                format!(
                    "a standby needs its master as an upstream ranked above itself (priority \
                     below local_priority {}): otherwise it serves with the pushed accounts \
                     while the master is up",
                    server.local_priority
                ),
            );
        }
        if !server.account_sync.peers.is_empty() {
            problems.push(
                format!("{base}.account_sync.peers"),
                "is set on a standby (account_sync.receive): a standby only receives accounts",
            );
        }
    }
    if server.account_sync.receive && server.uses_external_provider() {
        problems.push(
            format!("{base}.account_sync.receive"),
            "has no effect with an external account_provider (the region logs in like a master \
             and refuses pushes)",
        );
    }
    // `master_remote_source.url` next to `enabled: true` is no problem: the
    // remote-account producer takes over when the region's client fails to
    // start (`collect_initialized_clients` leaves the region out).

    check_schema_bundles(region, &base, server, problems);
    if server.enabled {
        check_client(region, &base, server, problems);
    } else if server.runs_remote_producer() {
        check_ciphers(&base, server, problems);
    }

    for (i, upstream) in server.upstreams.iter().enumerate() {
        problems.private_url(format!("{base}.upstreams.{i}.url"), &upstream.url);
    }
    for (i, route) in server.egress.iter().enumerate() {
        if let Some(url) = route.url.as_deref() {
            problems.private_url(format!("{base}.egress.{i}.url"), url);
        }
    }
    for (i, peer) in server.account_sync.peers.iter().enumerate() {
        problems.private_url(format!("{base}.account_sync.peers.{i}.url"), &peer.url);
    }
    for (i, peer) in server.master_sync.notify.iter().enumerate() {
        problems.private_url(format!("{base}.master_sync.notify.{i}.url"), &peer.url);
    }
    problems.private_url(
        format!("{base}.master_remote_source.url"),
        &server.master_remote_source.url,
    );
}

/// `nuverse_schema_bundles_dir`: ignored on a CP region (it restores
/// nothing); on a Nuverse region that loads its bundle (a client, or a
/// remote-account producer) a directory that cannot be read or holds no
/// bundle set keeps the region from starting. A `nuverse_schema_bundle_path`
/// naming a directory is checked the same way. Only the layout is checked
/// (`scan_bundles`); a set whose bundle does not parse is passed over at
/// start.
fn check_schema_bundles(
    region: ServerRegion,
    base: &str,
    server: &ServerConfig,
    problems: &mut Problems,
) {
    let path = format!("{base}.nuverse_schema_bundles_dir");
    if !crate::client::protocol::for_region(region).uses_schema_bundle() {
        if !server.nuverse_schema_bundles_dir.is_empty() {
            problems.push(
                path,
                format!(
                    "is ignored: {} answers with keyed data and restores nothing with a Nuverse                      schema bundle",
                    region.as_str()
                ),
            );
        }
        return;
    }
    if !(server.enabled || server.runs_remote_producer()) {
        return;
    }
    let (path, dir) = if !server.nuverse_schema_bundles_dir.is_empty() {
        (path, server.nuverse_schema_bundles_dir.as_str())
    } else if std::path::Path::new(&server.nuverse_schema_bundle_path).is_dir() {
        (
            format!("{base}.nuverse_schema_bundle_path"),
            server.nuverse_schema_bundle_path.as_str(),
        )
    } else {
        return;
    };
    match crate::client::schema_bundles::scan_bundles(std::path::Path::new(dir)) {
        Err(e) => problems.push(path, format!("{e}: the region does not start")),
        Ok(sets) if sets.is_empty() => problems.push(
            path,
            format!(
                "holds no bundle set (<name>/{} with a numeric gameVersion + {}): the region \
                 does not start",
                crate::client::schema_bundles::MANIFEST_FILE,
                crate::client::schema_bundles::BUNDLE_FILE
            ),
        ),
        Ok(_) => {}
    }
}

/// A region with `master_sync.source_url` (API and registry alike).
fn check_syncer(base: &str, server: &ServerConfig, problems: &mut Problems) {
    if !server.runs_syncer() {
        return;
    }
    for (field, value) in [
        ("master_dir", &server.master_dir),
        ("version_path", &server.version_path),
    ] {
        if value.is_empty() {
            problems.push(
                format!("{base}.{field}"),
                "is empty while master_sync.source_url is set: the sync is disabled",
            );
        }
    }
    if !server.master_sync.poll_cron.is_empty() {
        problems.cron(
            format!("{base}.master_sync.poll_cron"),
            &server.master_sync.poll_cron,
        );
    }
    problems.private_url(
        format!("{base}.master_sync.source_url"),
        &server.master_sync.source_url,
    );
}

/// What a region with a client (`enabled: true`) needs to start one.
fn check_client(region: ServerRegion, base: &str, server: &ServerConfig, problems: &mut Problems) {
    if server.api_url.trim().is_empty() {
        problems.push(format!("{base}.api_url"), "is empty on an enabled region");
    }
    check_ciphers(base, server, problems);
    match &server.account_provider {
        AccountProviderConfig::Local => {
            if server.account_dir.is_empty() {
                problems.push(
                    format!("{base}.account_dir"),
                    "is empty on an enabled region with local accounts",
                );
            }
        }
        AccountProviderConfig::External(provider) => {
            check_provider(region, base, provider, problems);
        }
    }
}

fn check_ciphers(base: &str, server: &ServerConfig, problems: &mut Problems) {
    if let Err(e) = sekai_crypto::SekaiCryptor::from_hex(&server.aes_key_hex, &server.aes_iv_hex) {
        problems.push(
            format!("{base}.aes_key_hex"),
            format!("aes_key_hex/aes_iv_hex: {e}"),
        );
    }
    if !(server.master_aes_key_hex.is_empty() && server.master_aes_iv_hex.is_empty()) {
        if let Err(e) = sekai_crypto::SekaiCryptor::from_hex(
            &server.master_aes_key_hex,
            &server.master_aes_iv_hex,
        ) {
            problems.push(
                format!("{base}.master_aes_key_hex"),
                format!("master_aes_key_hex/master_aes_iv_hex: {e}"),
            );
        }
    }
}

fn check_provider(
    region: ServerRegion,
    base: &str,
    provider: &ExternalAccountProviderConfig,
    problems: &mut Problems,
) {
    let path = format!("{base}.account_provider");
    if !crate::client::protocol::for_region(region).supports_account_provider() {
        problems.push(
            path.clone(),
            format!(
                "an external account provider is not supported for {}",
                region.as_str()
            ),
        );
    }
    if reqwest::Url::parse(&provider.base_url).is_err() {
        problems.push(format!("{path}.base_url"), "is not a URL");
    }
    if provider.group.trim().is_empty() {
        problems.push(format!("{path}.group"), "is empty");
    }
    let keys: std::collections::HashSet<_> = provider.account_keys.iter().collect();
    if keys.is_empty()
        || keys.len() != provider.account_keys.len()
        || keys.iter().any(|key| key.trim().is_empty())
    {
        problems.push(
            format!("{path}.account_keys"),
            "must list distinct, nonempty account keys",
        );
    }
    match (
        provider.token_env.trim().is_empty(),
        provider.token_file.trim().is_empty(),
    ) {
        (true, true) => problems.push(
            format!("{path}.token_env"),
            "the provider needs token_env or token_file",
        ),
        (false, false) => problems.push(
            format!("{path}.token_env"),
            "set only one of token_env and token_file",
        ),
        _ => {}
    }
}

fn serve_needs(role: ServeRole) -> &'static str {
    match role {
        ServeRole::Account => {
            "account needs enabled: true and either no account_sync.receive or an external \
             account_provider"
        }
        ServeRole::Standby => {
            "standby needs enabled: true, account_sync.receive: true and local accounts"
        }
        ServeRole::RouterOnly => "router_only needs enabled: false and at least one upstream",
        ServeRole::None => "none needs enabled: false and no upstreams",
    }
}

fn master_needs(role: MasterRole) -> &'static str {
    match role {
        MasterRole::Owner => {
            "owner needs enabled: true, enable_master_updater: true and a master_updater_cron"
        }
        MasterRole::Syncer => "syncer needs master_sync.source_url and no master producer",
        MasterRole::RemoteProducer => {
            "remote_producer needs enabled: false, master_remote_source.url, \
             enable_master_updater: true and a master_updater_cron"
        }
        MasterRole::None => "none needs no master producer and no master_sync.source_url",
    }
}

/// Why the scheduler would refuse `expr`, parsed exactly as it does
/// (`tokio_cron_scheduler::Job`, 6 fields with seconds).
fn cron_problem(expr: &str) -> Option<String> {
    tokio_cron_scheduler::Job::new_async(expr, |_, _| Box::pin(async {}))
        .err()
        .map(|e| {
            format!(
                "'{expr}' is not a valid cron expression (6 fields: sec min hour day month \
                 weekday): {e}"
            )
        })
}

/// The address of an `http://` URL whose host is a public IP literal (host
/// names cannot be judged here). Never returns the URL: it can carry a token.
fn cleartext_public_host(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url.trim()).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let host = url
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let ip: IpAddr = host.parse().ok()?;
    (!is_private_ip(ip)).then(|| ip.to_string())
}

/// Loopback, RFC 1918, CGNAT (100.64.0.0/10, tailnet addresses), link-local,
/// IPv6 unique local (fc00::/7, tailnet) and link-local addresses.
/// Whether this process runs in a container (Docker's `/.dockerenv`,
/// Podman's `/run/.containerenv`), looking under `root`.
fn running_in_container(root: &std::path::Path) -> bool {
    root.join(".dockerenv").exists() || root.join("run/.containerenv").exists()
}

pub(crate) fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || (a == 100 && b & 0xc0 == 64)
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_private_ip(IpAddr::V4(v4)),
            None => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
        },
    }
}

impl ConfigFile {
    /// What every binary does right after logging starts: warn about keys no
    /// setting takes and about secrets left unresolved in settings it does
    /// not read, log each region's roles (API), warn about every deprecated
    /// feature the config uses ([`Config::deprecations`]), log every
    /// [`Config::validate`] problem, and with `strict_config: true` fail
    /// when there is one.
    pub fn startup_check(&self, program: Program) -> anyhow::Result<()> {
        for key in &self.unknown_keys {
            warn!(
                "Config key {} is not a setting {} reads; it is ignored (a typo, or a key of \
                 another version?)",
                key,
                program.name()
            );
        }
        for secret in &self.unresolved_secrets {
            warn!(
                "Config secret not resolved: {}; {} does not read this setting, so it stays unset",
                secret,
                program.name()
            );
        }
        if program == Program::Api {
            for (region, server) in self.config.sorted_servers() {
                info!(
                    "{} Roles: {}",
                    region.as_str().to_uppercase(),
                    server.roles().describe()
                );
            }
        }
        // Logged once per start, never refused (strict_config included):
        // each still works as before until the next major version.
        for deprecated in self.config.deprecations(program) {
            warn!("Deprecated: {}", deprecated);
        }
        let in_container = running_in_container(std::path::Path::new("/"));
        if program == Program::Relay {
            if let Some(reminder) = self.config.relay_container_reminder(in_container) {
                info!("{}", reminder);
            }
        }
        let problems = self.config.validate_for(program, in_container);
        if problems.is_empty() {
            return Ok(());
        }
        if self.config.strict_config {
            anyhow::bail!(
                "strict_config: {} config problem(s) for {}: {}",
                problems.len(),
                program.name(),
                problems
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            );
        }
        for problem in &problems {
            warn!("Config problem: {}", problem);
        }
        warn!(
            "{} config problem(s) found; {} starts anyway (strict_config: true refuses to)",
            problems.len(),
            program.name()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests;
