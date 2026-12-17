//! A region's roles on a haruki-sekai-api node: how it serves game calls
//! (`serve`) and where its master data comes from (`master`).
//!
//! Both can be declared (`servers.<region>.serve` / `.master`); either way the
//! legacy fields still decide what the node does, and the role they imply
//! ([`ServerConfig::inferred_serve`], [`ServerConfig::inferred_master`]) is
//! exactly what the API ran before roles existed. A declared role is checked
//! against them at startup (`Config::validate`): a mismatch is a config
//! problem, never a silent change of behaviour.

use std::fmt;

use serde::Deserialize;

use super::{AccountProviderConfig, ServerConfig};

/// How a region serves game API calls on this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServeRole {
    /// Logs in with its own accounts (local files or an external account
    /// provider): `enabled: true`, not a standby.
    Account,
    /// Holds the accounts its master pushes (`account_sync.receive: true`,
    /// local accounts) and logs in only for its own router's fallback:
    /// `enabled: true`.
    Standby,
    /// No local accounts; calls go to `upstreams` only: `enabled: false` with
    /// at least one upstream.
    RouterOnly,
    /// Not served on this node: `enabled: false`, no upstreams.
    None,
}

impl ServeRole {
    pub fn as_str(self) -> &'static str {
        match self {
            ServeRole::Account => "account",
            ServeRole::Standby => "standby",
            ServeRole::RouterOnly => "router_only",
            ServeRole::None => "none",
        }
    }
}

impl fmt::Display for ServeRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a region's master data comes from on this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MasterRole {
    /// Runs the master producer with this node's accounts:
    /// `enabled: true`, `enable_master_updater: true`, a `master_updater_cron`.
    Owner,
    /// Pulls the owner's bundle: `master_sync.source_url` set (and no
    /// producer).
    Syncer,
    /// Runs the master producer on a peer's accounts:
    /// `master_remote_source.url`, `enable_master_updater: true`, a
    /// `master_updater_cron` and `enabled: false`.
    RemoteProducer,
    /// None of the above.
    None,
}

impl MasterRole {
    pub fn as_str(self) -> &'static str {
        match self {
            MasterRole::Owner => "owner",
            MasterRole::Syncer => "syncer",
            MasterRole::RemoteProducer => "remote_producer",
            MasterRole::None => "none",
        }
    }
}

impl fmt::Display for MasterRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl ServerConfig {
    /// The serving role the legacy fields give the region (what the API
    /// does with it, declared role or not).
    pub fn inferred_serve(&self) -> ServeRole {
        if self.enabled {
            if self.is_standby() {
                ServeRole::Standby
            } else {
                ServeRole::Account
            }
        } else if self.upstreams.is_empty() {
            ServeRole::None
        } else {
            ServeRole::RouterOnly
        }
    }

    /// The master role the legacy fields give the region. A region that both
    /// produces and pulls (a config problem) reports its producer role.
    pub fn inferred_master(&self) -> MasterRole {
        if self.runs_local_producer() {
            MasterRole::Owner
        } else if self.runs_remote_producer() {
            MasterRole::RemoteProducer
        } else if self.runs_syncer() {
            MasterRole::Syncer
        } else {
            MasterRole::None
        }
    }

    /// The scheduler runs a local master producer: the region has a client
    /// (`enabled`), `enable_master_updater` and a cron.
    pub(crate) fn runs_local_producer(&self) -> bool {
        self.enabled && self.enable_master_updater && !self.master_updater_cron.is_empty()
    }

    /// The scheduler runs a remote-account producer: no client, a
    /// `master_remote_source.url`, `enable_master_updater` and a cron.
    pub(crate) fn runs_remote_producer(&self) -> bool {
        !self.enabled
            && !self.master_remote_source.url.is_empty()
            && self.enable_master_updater
            && !self.master_updater_cron.is_empty()
    }

    /// A master syncer is built for the region (`build_syncers`; it still
    /// needs `master_dir` and `version_path`).
    pub(crate) fn runs_syncer(&self) -> bool {
        !self.master_sync.source_url.is_empty()
    }

    /// Whether the region's accounts come from an external provider.
    pub(crate) fn uses_external_provider(&self) -> bool {
        matches!(self.account_provider, AccountProviderConfig::External(_))
    }

    /// The region's roles as the API runs them, with whether each was
    /// declared.
    pub fn roles(&self) -> RegionRoles {
        RegionRoles {
            serve: self.inferred_serve(),
            serve_declared: self.serve,
            master: self.inferred_master(),
            master_declared: self.master,
        }
    }
}

/// A region's effective roles (from the legacy fields) and the declared ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionRoles {
    pub serve: ServeRole,
    pub serve_declared: Option<ServeRole>,
    pub master: MasterRole,
    pub master_declared: Option<MasterRole>,
}

impl RegionRoles {
    /// `serve account (inferred), master owner (declared)`: the startup log.
    pub fn describe(&self) -> String {
        fn how<R: PartialEq + fmt::Display>(effective: R, declared: Option<R>) -> String {
            match declared {
                None => "inferred".to_string(),
                Some(declared) if declared == effective => "declared".to_string(),
                Some(declared) => format!("inferred; the declared {declared} does not match"),
            }
        }
        format!(
            "serve {} ({}), master {} ({})",
            self.serve,
            how(self.serve, self.serve_declared),
            self.master,
            how(self.master, self.master_declared)
        )
    }
}
