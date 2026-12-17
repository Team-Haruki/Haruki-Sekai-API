//! Deprecated features a config switches on ([`Config::deprecations`]).
//!
//! Each one still works exactly as before; the binary only logs it once at
//! startup ([`ConfigFile::startup_check`](super::ConfigFile::startup_check)),
//! with the page that explains the replacement. A deprecation is never a
//! [`ConfigProblem`](super::ConfigProblem): `strict_config` does not refuse
//! it. Every feature listed here is removed in the next major version
//! (`docs/deprecations.md`).

use std::fmt;

use super::{BlobStoreKind, Config, MasterRole, Program};

/// Where the replacements are documented (the public repository's copy of
/// `docs/deprecations.md`).
pub const DEPRECATIONS_DOC: &str =
    "https://github.com/Team-Haruki/Haruki-Sekai-API/blob/main/docs/deprecations.md";

/// A deprecated feature this node uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deprecated {
    /// `master_database.enabled`: the in-sync ingest the producer, the
    /// syncer and the registry run after a publish (`ingest_engine`).
    InSyncIngest,
    /// The `run_ingest` binary (the same engine over every `master_dir`).
    RunIngest,
    /// `registry.state_dsn` empty: registry state in JSON files.
    RegistryFileState,
    /// `registry.blob_store: fs`: master file content served from the
    /// master directories.
    RegistryFsBlobStore,
    /// `git.enabled` on an API node whose publish pipeline pushes: a region
    /// runs a master producer or the master syncer.
    ProducerGitPush,
}

impl Deprecated {
    /// The setting (dotted path) or binary that switches it on.
    pub fn setting(self) -> &'static str {
        match self {
            Deprecated::InSyncIngest => "master_database.enabled",
            Deprecated::RunIngest => "run_ingest",
            Deprecated::RegistryFileState => "registry.state_dsn",
            Deprecated::RegistryFsBlobStore => "registry.blob_store",
            Deprecated::ProducerGitPush => "git.enabled",
        }
    }

    /// What is deprecated and what replaces it, in one line.
    pub fn message(self) -> &'static str {
        match self {
            Deprecated::InSyncIngest => {
                "the in-sync master ingest is deprecated; run the master_ingest binary instead \
                 (from the registry, or `ingest.source: local` to read the master directories)"
            }
            Deprecated::RunIngest => {
                "run_ingest is deprecated; run the master_ingest binary instead (`ingest.source: \
                 local` reads the same master directories)"
            }
            Deprecated::RegistryFileState => {
                "unset, so the registry keeps its state in JSON files, which is deprecated; set a \
                 database DSN (PostgreSQL, or a SQLite file on a single node, e.g. \
                 sqlite://./Data/registry/state.db?mode=rwc)"
            }
            Deprecated::RegistryFsBlobStore => {
                "fs (master files served from the master directories) is deprecated; set `pg` \
                 (content kept in the state database, PostgreSQL or SQLite)"
            }
            Deprecated::ProducerGitPush => {
                "git push from the master producer or syncer of an API node is deprecated; let \
                 master_registry push (it pulls this node's master data and owns git)"
            }
        }
    }

    /// The section of `docs/deprecations.md` that explains the migration.
    pub fn anchor(self) -> &'static str {
        match self {
            Deprecated::InSyncIngest | Deprecated::RunIngest => "in-sync-ingest-and-run_ingest",
            Deprecated::RegistryFileState | Deprecated::RegistryFsBlobStore => {
                "registry-file-state-and-fs-blob-store"
            }
            Deprecated::ProducerGitPush => "producer-git-push",
        }
    }
}

impl fmt::Display for Deprecated {
    /// `master_database.enabled: the in-sync ... (removed in the next major
    /// version; migration: <doc>#<anchor>)`: the startup warning.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} (removed in the next major version; migration: {}#{})",
            self.setting(),
            self.message(),
            DEPRECATIONS_DOC,
            self.anchor()
        )
    }
}

impl Config {
    /// The deprecated features `program` runs with this config, in a stable
    /// order. Empty on a node that uses none (every production node).
    pub fn deprecations(&self, program: Program) -> Vec<Deprecated> {
        let mut found = Vec::new();
        match program {
            Program::Api => {
                if self.master_database.enabled {
                    found.push(Deprecated::InSyncIngest);
                }
                // Every region whose publish pipeline runs the git stage.
                let publishes = self.servers.values().any(|server| {
                    matches!(
                        server.inferred_master(),
                        MasterRole::Owner | MasterRole::RemoteProducer | MasterRole::Syncer
                    )
                });
                if self.git.enabled && publishes {
                    found.push(Deprecated::ProducerGitPush);
                }
            }
            Program::Registry => {
                if self.master_database.enabled {
                    found.push(Deprecated::InSyncIngest);
                }
                if self.registry.state_dsn.trim().is_empty() {
                    found.push(Deprecated::RegistryFileState);
                }
                if self.registry.blob_store == BlobStoreKind::Fs {
                    found.push(Deprecated::RegistryFsBlobStore);
                }
            }
            Program::Ingest | Program::Relay => {}
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::secrets::Sources;
    use crate::config::ConfigFile;

    fn load(text: &str) -> ConfigFile {
        let env = |_: &str| Some("env-value".to_string());
        let read_file = |_: &str| Err(std::io::Error::other("no files in this test"));
        Config::from_yaml_with(
            text,
            None,
            &Sources {
                env: &env,
                read_file: &read_file,
            },
        )
        .unwrap()
    }

    fn found(text: &str, program: Program) -> Vec<Deprecated> {
        load(text).config.deprecations(program)
    }

    const PRIMARY: &str = include_str!("../testdata/config/primary.yaml");
    const STANDBY: &str = include_str!("../testdata/config/standby.yaml");
    const REGISTRY: &str = include_str!("../testdata/config/registry.yaml");
    const INGEST: &str = include_str!("../testdata/config/ingest.yaml");
    const RELAY: &str = include_str!("../testdata/config/relay.yaml");

    /// No production node uses a deprecated feature, so none of them logs a
    /// deprecation.
    #[test]
    fn production_configs_use_nothing_deprecated() {
        for (name, text, program) in [
            ("primary", PRIMARY, Program::Api),
            ("standby", STANDBY, Program::Api),
            ("registry", REGISTRY, Program::Registry),
            ("ingest", INGEST, Program::Ingest),
            ("relay", RELAY, Program::Relay),
        ] {
            assert_eq!(found(text, program), Vec::new(), "{name}");
        }
    }

    #[test]
    fn in_sync_ingest_is_reported_by_the_binaries_that_run_it() {
        let text = "backend: {}\nmaster_database: {enabled: true, dsn: 'postgres://h/db'}\n\
                    registry: {state_dsn: 'sqlite://s.db', blob_store: pg}\n";
        assert_eq!(found(text, Program::Api), vec![Deprecated::InSyncIngest]);
        assert_eq!(
            found(text, Program::Registry),
            vec![Deprecated::InSyncIngest]
        );
        assert_eq!(found(text, Program::Ingest), Vec::new());
        assert_eq!(found(text, Program::Relay), Vec::new());
    }

    /// Git on an API node is the publish pipeline's push only when a region
    /// runs a producer (local or remote-account) or the syncer; the
    /// registry's push is not deprecated.
    #[test]
    fn producer_git_push_needs_git_and_a_publishing_region() {
        let owner = "backend: {}\ngit: {enabled: true}\nservers: {jp: {enabled: true, \
                     enable_master_updater: true, master_updater_cron: '7 * * * * *'}}\n";
        assert_eq!(
            found(owner, Program::Api),
            vec![Deprecated::ProducerGitPush]
        );
        let remote = "backend: {}\ngit: {enabled: true}\nservers: {cn: {enabled: false, \
                      enable_master_updater: true, master_updater_cron: '7 * * * * *', \
                      master_remote_source: {url: 'http://10.0.0.1:9999'}}}\n";
        assert_eq!(
            found(remote, Program::Api),
            vec![Deprecated::ProducerGitPush]
        );
        let syncer = "backend: {}\ngit: {enabled: true}\nservers: {jp: {enabled: true, \
                      master_sync: {source_url: 'http://10.0.0.1:9999'}}}\n";
        assert_eq!(
            found(syncer, Program::Api),
            vec![Deprecated::ProducerGitPush]
        );
        // A region that neither produces nor syncs pushes nothing.
        let serving = "backend: {}\ngit: {enabled: true}\nservers: {jp: {enabled: true}}\n";
        assert_eq!(found(serving, Program::Api), Vec::new());
        let no_git = owner.replace("git: {enabled: true}", "git: {enabled: false}");
        assert_eq!(found(&no_git, Program::Api), Vec::new());
        // The registry owns git: never reported there.
        let registry = format!("{owner}registry: {{state_dsn: 'sqlite://s.db', blob_store: pg}}\n");
        assert_eq!(found(&registry, Program::Registry), Vec::new());
    }

    #[test]
    fn registry_file_state_and_fs_blob_store_are_reported_separately() {
        assert_eq!(
            found("backend: {}\n", Program::Registry),
            vec![
                Deprecated::RegistryFileState,
                Deprecated::RegistryFsBlobStore
            ]
        );
        assert_eq!(
            found(
                "backend: {}\nregistry: {state_dsn: 'postgres://h/db'}\n",
                Program::Registry
            ),
            vec![Deprecated::RegistryFsBlobStore]
        );
        // The single-node alternative: SQLite state with the blob store in it.
        assert_eq!(
            found(
                "backend: {}\nregistry: {state_dsn: 'sqlite://./Data/registry/state.db?mode=rwc', \
                 blob_store: pg}\n",
                Program::Registry
            ),
            Vec::new()
        );
        // The API does not run the registry.
        assert_eq!(found("backend: {}\n", Program::Api), Vec::new());
    }

    #[test]
    fn the_warning_names_the_setting_and_links_the_migration() {
        for deprecated in [
            Deprecated::InSyncIngest,
            Deprecated::RunIngest,
            Deprecated::RegistryFileState,
            Deprecated::RegistryFsBlobStore,
            Deprecated::ProducerGitPush,
        ] {
            let line = deprecated.to_string();
            assert!(line.starts_with(deprecated.setting()), "{line}");
            assert!(line.contains("removed in the next major version"), "{line}");
            assert!(
                line.ends_with(&format!("{DEPRECATIONS_DOC}#{})", deprecated.anchor())),
                "{line}"
            );
        }
        // Every anchor is a heading of the page.
        let doc = include_str!("../../docs/deprecations.md");
        for anchor in [
            "in-sync-ingest-and-run_ingest",
            "registry-file-state-and-fs-blob-store",
            "producer-git-push",
        ] {
            let heading = doc
                .lines()
                .filter_map(|l| l.strip_prefix("## "))
                .map(github_anchor)
                .find(|a| a == anchor);
            assert!(heading.is_some(), "no heading for #{anchor}");
        }
    }

    /// GitHub's heading anchor: lowercase, spaces to `-`, punctuation other
    /// than `-` and `_` dropped.
    fn github_anchor(heading: &str) -> String {
        heading
            .trim()
            .to_lowercase()
            .chars()
            .filter_map(|c| match c {
                ' ' => Some('-'),
                c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c),
                _ => None,
            })
            .collect()
    }

    /// A deprecation is not a problem: strict_config still starts.
    #[test]
    fn strict_config_does_not_refuse_a_deprecation() {
        let file = load(
            "strict_config: true\nbackend: {}\n\
             registry: {music_metas: {enabled: false}}\n",
        );
        assert_eq!(file.config.deprecations(Program::Registry).len(), 2);
        assert!(file.config.validate(Program::Registry).is_empty());
        file.startup_check(Program::Registry).unwrap();
    }
}
