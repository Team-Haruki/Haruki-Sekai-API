//! Reading the config file: the typed parse (same deserializer, so the same
//! values and error messages as before), the keys no field takes, and the
//! secret indirection pass (`secrets`).

use super::secrets::{self, Sources};
use super::{AccountProviderConfig, Config, Program};

/// A parsed config file and the keys in it that no setting takes.
#[derive(Debug, Clone)]
pub struct ConfigFile {
    pub config: Config,
    /// Dotted paths (`backend.ssl`, `servers.jp.upstreams.0.prioirty`) of the
    /// keys the file sets that no setting reads: typos, keys of a newer
    /// version, removed keys. Logged as a warning at startup, never refused.
    pub unknown_keys: Vec<String>,
    /// `X_env` / `X_file` indirections that could not be resolved in
    /// settings the loading binary does not read (each message names the
    /// setting and the variable or file, never a value). Those settings stay
    /// unset; logged as a warning at startup.
    pub unresolved_secrets: Vec<String>,
}

impl Config {
    /// Load the file `CONFIG_PATH` names (default `haruki-sekai-configs.yaml`
    /// in the working directory), every secret resolved (tools that read
    /// any section; a missing one stops them).
    pub fn load() -> anyhow::Result<Self> {
        Ok(Self::load_file_from(&sekai_http::bootstrap::config_path(), None)?.config)
    }

    /// The file `CONFIG_PATH` names, loaded for `program`: secrets of
    /// settings it does not read may stay unresolved (see
    /// [`ConfigFile::unresolved_secrets`]). With the keys no setting takes,
    /// for the startup check (`ConfigFile::startup_check`).
    pub fn load_file(program: Program) -> anyhow::Result<ConfigFile> {
        Self::load_file_from(&sekai_http::bootstrap::config_path(), Some(program))
    }

    /// Load the file at `path` for `program` (`None`: every secret must
    /// resolve).
    pub fn load_file_from(path: &str, program: Option<Program>) -> anyhow::Result<ConfigFile> {
        let bytes = std::fs::read(path)
            .map_err(|e| anyhow::anyhow!("Failed to open config file '{}': {}", path, e))?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|e| anyhow::anyhow!("Failed to parse config: {}", e))?;
        Self::from_yaml_with(text, program, &Sources::process())
    }

    /// Parse a config document, resolving every secret from the process
    /// environment and files.
    pub fn from_yaml(text: &str) -> anyhow::Result<ConfigFile> {
        Self::from_yaml_with(text, None, &Sources::process())
    }

    pub(super) fn from_yaml_with(
        text: &str,
        program: Option<Program>,
        sources: &Sources<'_>,
    ) -> anyhow::Result<ConfigFile> {
        let mut unknown_keys = Vec::new();
        let mut config: Config =
            serde_ignored::deserialize(serde_yaml::Deserializer::from_str(text), |path| {
                unknown_keys.push(dotted(&path))
            })
            .map_err(|e| anyhow::anyhow!("Failed to parse config: {}", e))?;
        // serde_ignored cannot see into the internally tagged
        // `account_provider`: the external provider collects its own.
        for (region, server) in &config.servers {
            if let AccountProviderConfig::External(provider) = &server.account_provider {
                unknown_keys.extend(
                    provider
                        .unknown_keys
                        .iter()
                        .map(|key| format!("servers.{}.account_provider.{key}", region.as_str())),
                );
            }
        }
        // Only a file that uses an indirection is read a second time
        // (untyped, only to find the `X_env` / `X_file` values): the typed
        // parse above stays the source of every other value, and a file
        // without one is exactly the typed parse.
        let mut unresolved_secrets = Vec::new();
        let indirections = secrets::indirection_keys(&mut config);
        if unknown_keys.iter().any(|key| indirections.contains(key)) {
            let raw: secrets::Raw = serde_yaml::from_str(text)
                .map_err(|e| anyhow::anyhow!("Failed to parse config: {}", e))?;
            let reads = |path: &str| program.is_none_or(|program| secrets::reads(program, path));
            let resolved = secrets::resolve(&raw, &mut config, sources, &reads)?;
            unknown_keys.retain(|key| !resolved.used.contains(key));
            unresolved_secrets = resolved.unresolved;
        }
        unknown_keys.sort();
        unknown_keys.dedup();
        Ok(ConfigFile {
            config,
            unknown_keys,
            unresolved_secrets,
        })
    }
}

/// `backend.ssl`, `servers.jp.upstreams.0.prioirty`: map keys and sequence
/// indices; `Option` and newtype layers add nothing.
fn dotted(path: &serde_ignored::Path<'_>) -> String {
    fn push(path: &serde_ignored::Path<'_>, out: &mut Vec<String>) {
        use serde_ignored::Path;
        match path {
            Path::Root => {}
            Path::Seq { parent, index } => {
                push(parent, out);
                out.push(index.to_string());
            }
            Path::Map { parent, key } => {
                push(parent, out);
                out.push(key.clone());
            }
            Path::Some { parent }
            | Path::NewtypeStruct { parent }
            | Path::NewtypeVariant { parent } => push(parent, out),
        }
    }
    let mut segments = Vec::new();
    push(path, &mut segments);
    segments.join(".")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServerRegion;

    #[test]
    fn unknown_keys_are_listed_by_path_and_never_refused() {
        let file = Config::from_yaml(
            r#"
backend:
  port: 9998
  ssl: false
  main_log_file: "./main.log"
database:
  enabled: false
  driver: "postgres"
servers:
  jp:
    upstreams:
      - url: "http://10.0.0.1:9999"
        prioirty: 1
    master_sync: {source_url: "", pol_cron: ""}
ingest:
  registry_url: "http://127.0.0.1:9998"
  targets: [{name: main, dsn: "postgres://h/d", tabels: all}]
typo_section: {a: 1}
"#,
        )
        .unwrap();
        assert_eq!(
            file.unknown_keys,
            [
                "backend.main_log_file",
                "backend.ssl",
                "database.driver",
                "ingest.targets.0.tabels",
                "servers.jp.master_sync.pol_cron",
                "servers.jp.upstreams.0.prioirty",
                "typo_section",
            ]
        );
        // The known values are those of the plain typed parse.
        assert_eq!(file.config.backend.port, 9998);
        assert_eq!(
            file.config.servers[&ServerRegion::Jp].upstreams[0].priority,
            10
        );
    }

    /// The typed parse is the same deserializer as before: an unquoted
    /// all-digit key stays the exact string (an untyped round trip would
    /// make it a float), and errors keep their location.
    #[test]
    fn values_and_errors_match_the_plain_typed_parse() {
        let yaml = "backend: {}\nservers:\n  jp:\n    aes_key_hex: 00112233445566778899001122334455\n    aes_iv_hex: 0123\n";
        let file = Config::from_yaml(yaml).unwrap();
        let jp = &file.config.servers[&ServerRegion::Jp];
        assert_eq!(jp.aes_key_hex, "00112233445566778899001122334455");
        assert_eq!(jp.aes_iv_hex, "0123");
        let plain: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(plain.servers[&ServerRegion::Jp].aes_key_hex, jp.aes_key_hex);

        let bad = "backend:\n  port: not-a-port\n";
        let error = Config::from_yaml(bad).unwrap_err().to_string();
        let plain = serde_yaml::from_str::<Config>(bad).unwrap_err().to_string();
        assert_eq!(error, format!("Failed to parse config: {plain}"));
        assert!(error.contains("line 2"), "{error}");
        let missing = Config::from_yaml("redis: {}\n").unwrap_err().to_string();
        assert!(missing.contains("backend"), "{missing}");
    }

    /// The typed parse takes a repeated key (the last one wins in a map, an
    /// ignored key is ignored twice); loading must too, or a long
    /// hand-edited file that starts today would stop after an upgrade.
    #[test]
    fn repeated_keys_load_as_in_the_plain_typed_parse() {
        let yaml = r#"
backend:
  port: 9998
  ssl: false
  ssl: true
servers:
  jp: {master_dir: /first}
  jp:
    master_dir: /second
    headers: {A: x, A: y}
"#;
        let plain: Config = serde_yaml::from_str(yaml).unwrap();
        let file = Config::from_yaml(yaml).unwrap();
        assert_eq!(file.unknown_keys, ["backend.ssl"]);
        let jp = &file.config.servers[&ServerRegion::Jp];
        assert_eq!(jp.master_dir, "/second");
        assert_eq!(jp.headers["A"], "y");
        assert_eq!(
            format!("{:?}", jp),
            format!("{:?}", plain.servers[&ServerRegion::Jp])
        );
        assert_eq!(file.config.backend.port, plain.backend.port);
    }

    const PROVIDER: &str = "backend: {}\nservers:\n  cn:\n    account_provider: {kind: external, \
                            base_url: 'http://10.0.0.3', group: g, account_keys: [a]";

    /// serde_ignored cannot see into the tagged `account_provider`; the
    /// external block reports its own unknown keys.
    #[test]
    fn unknown_keys_of_an_external_provider_are_listed() {
        let file = Config::from_yaml(&format!(
            "{PROVIDER}, token_env: T, token_flie: /x, acount_keys: [b]}}\n"
        ))
        .unwrap();
        assert_eq!(
            file.unknown_keys,
            [
                "servers.cn.account_provider.acount_keys",
                "servers.cn.account_provider.token_flie",
            ]
        );
        let AccountProviderConfig::External(provider) =
            &file.config.servers[&ServerRegion::Cn].account_provider
        else {
            panic!("external provider");
        };
        assert_eq!(
            (provider.token_env.as_str(), provider.token_file.as_str()),
            ("T", "")
        );
        assert_eq!(provider.account_keys, ["a"]);
    }

    /// A provider block without a token source does not load, as when
    /// `token_env` was a required key (it used to start the node without the
    /// region instead, now that the key is optional).
    #[test]
    fn an_external_provider_needs_a_token_source() {
        let error = Config::from_yaml(&format!("{PROVIDER}}}\n"))
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("Failed to parse config: "), "{error}");
        assert!(error.contains("needs token_env or token_file"), "{error}");
        // A typo for the key is reported by the same error.
        let error = Config::from_yaml(&format!("{PROVIDER}, token_flie: /x}}\n"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("needs token_env or token_file"), "{error}");
        for source in [
            "token_env: T",
            "token_file: /run/secrets/t",
            "token_env: ''",
        ] {
            Config::from_yaml(&format!("{PROVIDER}, {source}}}\n")).unwrap();
        }
    }

    #[test]
    fn load_file_from_reports_open_and_parse_errors() {
        let dir = std::env::temp_dir().join(format!("haruki_config_load_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.yaml");
        std::fs::write(&good, "backend: {port: 1234}\nbackend_typo: 1\n").unwrap();
        let file = Config::load_file_from(good.to_str().unwrap(), None).unwrap();
        assert_eq!(file.config.backend.port, 1234);
        assert_eq!(file.unknown_keys, ["backend_typo"]);

        let missing = dir.join("missing.yaml");
        let error = Config::load_file_from(missing.to_str().unwrap(), None)
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(&format!(
                "Failed to open config file '{}': ",
                missing.display()
            )),
            "{error}"
        );
        let bad = dir.join("bad.yaml");
        std::fs::write(&bad, "backend: [unclosed\n").unwrap();
        let error = Config::load_file_from(bad.to_str().unwrap(), None)
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("Failed to parse config: "), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
