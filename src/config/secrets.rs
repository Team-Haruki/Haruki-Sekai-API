//! Secret indirection: every secret field `X` (tokens, passwords, AES keys,
//! DSNs, URLs that carry credentials) may instead be given as `X_env` (the
//! name of an environment variable holding the value) or `X_file` (a file
//! holding it; trailing line breaks are dropped, e.g. a Docker or Kubernetes
//! secret).
//!
//! The typed config is parsed as before; this pass then looks up the `_env` /
//! `_file` keys next to each secret field in the same YAML document and
//! writes the value into the field. It refuses (a load error naming the path,
//! never the value) a field given more than once, an unset or empty
//! environment variable, and an unreadable or empty file: a missing secret
//! must not turn into an empty token, which for several fields means "off".
//! An empty inline value counts as unset, so a template's `token: ""` can
//! stay next to a `token_env`.

use serde_yaml::Value;

use super::Config;

/// Where a secret field lives in [`Config`].
pub(super) enum Slot<'a> {
    /// A `String` field (empty = unset).
    Text(&'a mut String),
    /// An `Option<String>` field (`None` = unset; `Some("")` is meaningful
    /// for proxy overrides and egress routes, but counts as unset next to an
    /// `_env` / `_file` key).
    Optional(&'a mut Option<String>),
}

impl Slot<'_> {
    fn inline_is_set(&self) -> bool {
        match self {
            Slot::Text(value) => !value.is_empty(),
            Slot::Optional(value) => value.as_deref().is_some_and(|v| !v.is_empty()),
        }
    }

    fn set(&mut self, value: String) {
        match self {
            Slot::Text(slot) => **slot = value,
            Slot::Optional(slot) => **slot = Some(value),
        }
    }
}

/// Every secret field of `config` with its dotted path (`servers.jp.upstreams.0.token`).
pub(super) fn visit(config: &mut Config, f: &mut dyn FnMut(String, Slot<'_>)) {
    f("proxy".into(), Slot::Text(&mut config.proxy));
    f(
        "redis.password".into(),
        Slot::Text(&mut config.redis.password),
    );
    f("git.password".into(), Slot::Text(&mut config.git.password));
    f("git.proxy".into(), Slot::Optional(&mut config.git.proxy));

    let backend = &mut config.backend;
    f(
        "backend.sekai_user_jwt_signing_key".into(),
        Slot::Text(&mut backend.sekai_user_jwt_signing_key),
    );
    f(
        "backend.internal_token".into(),
        Slot::Text(&mut backend.internal_token),
    );
    let tokens = &mut backend.internal_tokens;
    for (name, slot) in [
        ("game_relay", &mut tokens.game_relay),
        ("account_push", &mut tokens.account_push),
        ("app_identity", &mut tokens.app_identity),
        ("master_read", &mut tokens.master_read),
        ("master_notify", &mut tokens.master_notify),
        ("egress_admin", &mut tokens.egress_admin),
        ("metrics", &mut tokens.metrics),
    ] {
        f(format!("backend.internal_tokens.{name}"), Slot::Text(slot));
    }

    f("database.dsn".into(), Slot::Text(&mut config.database.dsn));
    f(
        "master_database.dsn".into(),
        Slot::Text(&mut config.master_database.dsn),
    );
    for (i, server) in config.asset_updater_servers.iter_mut().enumerate() {
        f(
            format!("asset_updater_servers.{i}.authorization"),
            Slot::Text(&mut server.authorization),
        );
    }

    for (region, server) in config.servers.iter_mut() {
        let base = format!("servers.{}", region.as_str());
        for (name, slot) in [
            ("aes_key_hex", &mut server.aes_key_hex),
            ("aes_iv_hex", &mut server.aes_iv_hex),
            ("master_aes_key_hex", &mut server.master_aes_key_hex),
            ("master_aes_iv_hex", &mut server.master_aes_iv_hex),
        ] {
            f(format!("{base}.{name}"), Slot::Text(slot));
        }
        for (i, upstream) in server.upstreams.iter_mut().enumerate() {
            f(
                format!("{base}.upstreams.{i}.token"),
                Slot::Text(&mut upstream.token),
            );
        }
        for (i, egress) in server.egress.iter_mut().enumerate() {
            f(
                format!("{base}.egress.{i}.url"),
                Slot::Optional(&mut egress.url),
            );
        }
        for (i, peer) in server.account_sync.peers.iter_mut().enumerate() {
            f(
                format!("{base}.account_sync.peers.{i}.token"),
                Slot::Text(&mut peer.token),
            );
        }
        f(
            format!("{base}.master_sync.source_token"),
            Slot::Text(&mut server.master_sync.source_token),
        );
        for (i, peer) in server.master_sync.notify.iter_mut().enumerate() {
            f(
                format!("{base}.master_sync.notify.{i}.token"),
                Slot::Text(&mut peer.token),
            );
        }
        f(
            format!("{base}.master_remote_source.token"),
            Slot::Text(&mut server.master_remote_source.token),
        );
    }

    let registry = &mut config.registry;
    f("registry.token".into(), Slot::Text(&mut registry.token));
    f(
        "registry.state_dsn".into(),
        Slot::Text(&mut registry.state_dsn),
    );
    f(
        "registry.music_metas.proxy".into(),
        Slot::Optional(&mut registry.music_metas.proxy),
    );
    for (i, peer) in registry.subscribers.iter_mut().enumerate() {
        f(
            format!("registry.subscribers.{i}.token"),
            Slot::Text(&mut peer.token),
        );
    }
    for (i, peer) in registry.account_nodes.iter_mut().enumerate() {
        f(
            format!("registry.account_nodes.{i}.token"),
            Slot::Text(&mut peer.token),
        );
    }

    if let Some(ingest) = config.ingest.as_mut() {
        f(
            "ingest.webhook_token".into(),
            Slot::Text(&mut ingest.webhook_token),
        );
        for (i, target) in ingest.targets.iter_mut().enumerate() {
            f(
                format!("ingest.targets.{i}.dsn"),
                Slot::Text(&mut target.dsn),
            );
        }
    }
    if let Some(relay) = config.egress_relay.as_mut() {
        f("egress_relay.token".into(), Slot::Text(&mut relay.token));
    }
}

/// Every secret path of `config` (for tests and docs).
#[cfg(test)]
pub(super) fn paths(config: &mut Config) -> Vec<String> {
    let mut paths = Vec::new();
    visit(config, &mut |path, _| paths.push(path));
    paths
}

/// Where the resolver reads environment variables and files (injectable for
/// tests).
pub(super) struct Sources<'a> {
    pub env: &'a dyn Fn(&str) -> Option<String>,
    pub read_file: &'a dyn Fn(&str) -> std::io::Result<String>,
}

impl Sources<'static> {
    pub(super) fn process() -> Self {
        Sources {
            env: &|name| std::env::var(name).ok(),
            read_file: &|path| std::fs::read_to_string(path),
        }
    }
}

/// Fill every secret field that `raw` (the same document, untyped) gives as
/// `X_env` / `X_file`. Returns the dotted paths of the indirection keys it
/// used (so they are not reported as unknown); errors list every bad field.
pub(super) fn resolve(
    raw: &Value,
    config: &mut Config,
    sources: &Sources<'_>,
) -> anyhow::Result<Vec<String>> {
    let mut used = Vec::new();
    let mut errors = Vec::new();
    visit(config, &mut |path, mut slot| {
        let (parent, field) = match path.rsplit_once('.') {
            Some((parent, field)) => (lookup(raw, parent), field),
            None => (Some(raw), path.as_str()),
        };
        let Some(parent) = parent.and_then(Value::as_mapping) else {
            return;
        };
        let env_key = format!("{field}_env");
        let file_key = format!("{field}_file");
        let env = parent.get(env_key.as_str());
        let file = parent.get(file_key.as_str());
        if env.is_none() && file.is_none() {
            return;
        }
        let given = [slot.inline_is_set(), env.is_some(), file.is_some()];
        if given.iter().filter(|set| **set).count() > 1 {
            errors.push(format!(
                "{path}: set only one of {field}, {field}_env and {field}_file"
            ));
            return;
        }
        let value = if let Some(env) = env {
            used.push(format!("{path}_env"));
            from_env(&path, env, sources)
        } else {
            used.push(format!("{path}_file"));
            from_file(&path, file.unwrap_or(&Value::Null), sources)
        };
        match value {
            Ok(value) => slot.set(value),
            Err(error) => errors.push(error),
        }
    });
    if errors.is_empty() {
        Ok(used)
    } else {
        anyhow::bail!("Failed to resolve config secrets: {}", errors.join("; "))
    }
}

fn from_env(path: &str, name: &Value, sources: &Sources<'_>) -> Result<String, String> {
    let Some(name) = name.as_str().map(str::trim).filter(|n| !n.is_empty()) else {
        return Err(format!(
            "{path}_env must name an environment variable (a string)"
        ));
    };
    match (sources.env)(name) {
        Some(value) if !value.is_empty() => Ok(value),
        Some(_) => Err(format!("{path}_env: environment variable {name} is empty")),
        None => Err(format!(
            "{path}_env: environment variable {name} is not set"
        )),
    }
}

fn from_file(path: &str, file: &Value, sources: &Sources<'_>) -> Result<String, String> {
    let Some(file) = file.as_str().map(str::trim).filter(|f| !f.is_empty()) else {
        return Err(format!("{path}_file must be a file path (a string)"));
    };
    let content =
        (sources.read_file)(file).map_err(|e| format!("{path}_file: cannot read {file}: {e}"))?;
    let value = content.trim_end_matches(['\n', '\r']);
    if value.is_empty() {
        return Err(format!("{path}_file: {file} is empty"));
    }
    Ok(value.to_string())
}

/// The value at a dotted path: map keys, and sequence indices where the
/// value is a sequence.
fn lookup<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.')
        .try_fold(root, |value, segment| match value {
            Value::Sequence(items) => items.get(segment.parse::<usize>().ok()?),
            Value::Mapping(map) => map.get(segment),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServerRegion;
    use std::collections::HashMap;

    fn load_with(
        text: &str,
        env: &[(&str, &str)],
        files: &[(&str, &str)],
    ) -> anyhow::Result<crate::config::ConfigFile> {
        let env: HashMap<String, String> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let files: HashMap<String, String> = files
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let env_lookup = |name: &str| env.get(name).cloned();
        let read_file = |path: &str| {
            files
                .get(path)
                .cloned()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "not found"))
        };
        Config::from_yaml_with(
            text,
            &Sources {
                env: &env_lookup,
                read_file: &read_file,
            },
        )
    }

    #[test]
    fn secrets_come_from_env_vars_and_files() {
        let file = load_with(
            r#"
backend:
  sekai_user_jwt_signing_key_env: JWT_KEY
  internal_token: ""
  internal_token_file: /run/secrets/internal
  internal_tokens: {metrics_env: METRICS}
database: {enabled: true, dsn_file: /run/secrets/dsn}
servers:
  cn:
    aes_key_hex_env: CN_KEY
    upstreams: [{url: "http://10.0.0.1:9999", token_env: PEER}]
    egress:
      - {name: local, url: ""}
      - {name: relay, url: "", url_file: /run/secrets/relay}
ingest:
  registry_url: "http://127.0.0.1:9998"
  targets: [{name: main, dsn_env: INGEST_DSN}]
egress_relay: {listen: "10.0.0.1:9996", token_env: RELAY, allow_hosts: [h]}
"#,
            &[
                ("JWT_KEY", "jwt"),
                ("METRICS", "metrics-token"),
                ("CN_KEY", "00112233445566778899aabbccddeeff"),
                ("PEER", "peer-token"),
                ("INGEST_DSN", "postgres://h/d"),
                ("RELAY", "relay-token"),
            ],
            &[
                ("/run/secrets/internal", "internal\n"),
                ("/run/secrets/dsn", "postgres://u:p@h/d\r\n"),
                ("/run/secrets/relay", "http://relay:t@10.0.0.2:9996"),
            ],
        )
        .unwrap();
        assert!(file.unknown_keys.is_empty(), "{:?}", file.unknown_keys);
        let config = &file.config;
        assert_eq!(config.backend.sekai_user_jwt_signing_key, "jwt");
        assert_eq!(config.backend.internal_token, "internal");
        assert_eq!(config.backend.internal_tokens.metrics, "metrics-token");
        assert_eq!(config.database.dsn, "postgres://u:p@h/d");
        let cn = &config.servers[&ServerRegion::Cn];
        assert_eq!(cn.aes_key_hex, "00112233445566778899aabbccddeeff");
        assert_eq!(cn.upstreams[0].token, "peer-token");
        assert_eq!(cn.egress[0].url.as_deref(), Some(""), "untouched");
        assert_eq!(
            cn.egress[1].url.as_deref(),
            Some("http://relay:t@10.0.0.2:9996")
        );
        assert_eq!(
            config.ingest.as_ref().unwrap().targets[0].dsn,
            "postgres://h/d"
        );
        assert_eq!(config.egress_relay.as_ref().unwrap().token, "relay-token");
    }

    #[test]
    fn a_config_without_indirection_is_untouched() {
        let text = include_str!("../testdata/config/primary.yaml");
        let file = load_with(text, &[], &[]).unwrap();
        let plain: Config = serde_yaml::from_str(text).unwrap();
        let config = &file.config;
        // Field by field: a HashMap's Debug order differs between instances.
        assert_eq!(
            format!("{:?}", config.backend),
            format!("{:?}", plain.backend)
        );
        assert_eq!(format!("{:?}", config.redis), format!("{:?}", plain.redis));
        assert_eq!(
            format!("{:?}", config.database),
            format!("{:?}", plain.database)
        );
        assert_eq!(format!("{:?}", config.git), format!("{:?}", plain.git));
        assert_eq!(
            format!("{:?}", config.registry),
            format!("{:?}", plain.registry)
        );
        assert_eq!(
            format!("{:?}", config.asset_updater_servers),
            format!("{:?}", plain.asset_updater_servers)
        );
        for region in ServerRegion::ALL {
            assert_eq!(
                format!("{:?}", config.servers[&region]),
                format!("{:?}", plain.servers[&region]),
                "{}",
                region.as_str()
            );
        }
    }

    #[test]
    fn bad_indirections_are_load_errors_that_never_print_the_value() {
        let error = load_with(
            r#"
backend:
  internal_token: inline-secret
  internal_token_env: TOKEN
  sekai_user_jwt_signing_key_env: UNSET
registry:
  token_env: EMPTY
  state_dsn_file: /missing
  subscribers: [{url: "http://10.0.0.1", token_file: /empty}]
redis: {password_env: 42}
"#,
            &[("TOKEN", "env-secret"), ("EMPTY", "")],
            &[("/empty", "\n")],
        )
        .unwrap_err()
        .to_string();
        for expected in [
            "backend.internal_token: set only one of internal_token, internal_token_env and internal_token_file",
            "backend.sekai_user_jwt_signing_key_env: environment variable UNSET is not set",
            "registry.token_env: environment variable EMPTY is empty",
            "registry.state_dsn_file: cannot read /missing",
            "registry.subscribers.0.token_file: /empty is empty",
            "redis.password_env must name an environment variable",
        ] {
            assert!(error.contains(expected), "{expected}\n{error}");
        }
        assert!(error.starts_with("Failed to resolve config secrets: "));
        assert!(!error.contains("inline-secret") && !error.contains("env-secret"));
    }

    /// The secret fields `X_env` / `X_file` apply to (docs/configuration.md
    /// lists them): a new secret setting must be added to `visit`.
    #[test]
    fn every_secret_field_is_covered() {
        let mut file =
            load_with(include_str!("../testdata/config/primary.yaml"), &[], &[]).unwrap();
        let mut paths = paths(&mut file.config);
        paths.retain(|p| !p.starts_with("servers.") || p.starts_with("servers.cn."));
        assert_eq!(
            paths,
            [
                "proxy",
                "redis.password",
                "git.password",
                "git.proxy",
                "backend.sekai_user_jwt_signing_key",
                "backend.internal_token",
                "backend.internal_tokens.game_relay",
                "backend.internal_tokens.account_push",
                "backend.internal_tokens.app_identity",
                "backend.internal_tokens.master_read",
                "backend.internal_tokens.master_notify",
                "backend.internal_tokens.egress_admin",
                "backend.internal_tokens.metrics",
                "database.dsn",
                "master_database.dsn",
                "asset_updater_servers.0.authorization",
                "asset_updater_servers.1.authorization",
                "servers.cn.aes_key_hex",
                "servers.cn.aes_iv_hex",
                "servers.cn.master_aes_key_hex",
                "servers.cn.master_aes_iv_hex",
                "servers.cn.egress.0.url",
                "servers.cn.egress.1.url",
                "servers.cn.egress.2.url",
                "servers.cn.egress.3.url",
                "servers.cn.account_sync.peers.0.token",
                "servers.cn.master_sync.source_token",
                "servers.cn.master_sync.notify.0.token",
                "servers.cn.master_remote_source.token",
                "registry.token",
                "registry.state_dsn",
                "registry.music_metas.proxy",
            ]
        );
    }
}
