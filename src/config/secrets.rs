//! Secret indirection: every secret field `X` (tokens, passwords, AES keys,
//! DSNs, URLs that carry credentials) may instead be given as `X_env` (the
//! name of an environment variable holding the value) or `X_file` (a file
//! holding it; trailing line breaks are dropped, e.g. a Docker or Kubernetes
//! secret).
//!
//! The typed config is parsed as before; this pass then looks up the `_env` /
//! `_file` keys next to each secret field in the same YAML document and
//! writes the value into the field. It refuses (a load error naming the path,
//! never the value) a field given as both `_env` and `_file`, an unset or
//! empty environment variable, and an unreadable or empty file: a missing
//! secret must not turn into an empty token, which for several fields means
//! "off". A non-empty inline value wins over `_env` / `_file` (6.x ignored
//! those keys, so a file that has both keeps its meaning) and the
//! indirection keys are reported as ignored keys; an empty inline value
//! counts as unset, so a template's `token: ""` can stay next to a
//! `token_env`.
//!
//! The binaries share one file, so a binary only refuses the indirections of
//! settings it reads ([`reads`]): one it cannot resolve in a section it never
//! reads (the API's signing key in `master_registry`) is left unset and
//! warned about at startup. The pass runs only when the file has an
//! indirection key: a file without one is exactly the typed parse.

use std::collections::HashSet;
use std::fmt;

use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use super::{Config, Program};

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

    f(
        "auth.hydra.introspection.token".into(),
        Slot::Text(&mut config.auth.hydra.introspection.token),
    );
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

/// The dotted paths of every `X_env` / `X_file` key `config` could take.
/// An unknown key of the typed parse in this set means the file uses an
/// indirection.
pub(super) fn indirection_keys(config: &mut Config) -> HashSet<String> {
    let mut keys = HashSet::new();
    visit(config, &mut |path, _| {
        keys.insert(format!("{path}_env"));
        keys.insert(format!("{path}_file"));
    });
    keys
}

/// Whether `program` reads the secret at `path`. Errs on "reads": a setting
/// counts as unread only when the binary never touches it, so at worst an
/// indirection a binary does not need still stops it, as for every setting
/// before this check existed.
pub(super) fn reads(program: Program, path: &str) -> bool {
    let mut segments = path.split('.');
    let section = segments.next().unwrap_or_default();
    match program {
        Program::Api => !matches!(section, "registry" | "ingest" | "egress_relay"),
        Program::Registry => match section {
            "auth" | "database" | "redis" | "asset_updater_servers" | "ingest" | "egress_relay" => {
                false
            }
            "backend" => path != "backend.sekai_user_jwt_signing_key",
            // `servers.<region>.<field>`: the registry pulls and publishes;
            // it never calls a game server, a peer or a relay.
            "servers" => !matches!(
                segments.nth(1).unwrap_or_default(),
                "aes_key_hex"
                    | "aes_iv_hex"
                    | "master_aes_key_hex"
                    | "master_aes_iv_hex"
                    | "upstreams"
                    | "egress"
                    | "account_sync"
                    | "master_remote_source"
            ),
            _ => true,
        },
        // `/metrics` takes the `metrics` capability or the legacy token;
        // master_database.dsn is compared with the targets.
        Program::Ingest => {
            section == "ingest"
                || matches!(
                    path,
                    "backend.internal_token"
                        | "backend.internal_tokens.metrics"
                        | "master_database.dsn"
                )
        }
        // `backend.internal_tokens.metrics` (its `/metrics`) is used when it
        // resolves but not required: unresolved, `/metrics` answers 404.
        Program::Relay => section == "egress_relay",
    }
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

/// What [`resolve`] did.
#[derive(Debug, Default)]
pub(super) struct Resolved {
    /// Dotted paths of the indirection keys it took (so they are not
    /// reported as unknown).
    pub used: Vec<String>,
    /// Indirections it could not resolve in settings the binary does not
    /// read: left unset, warned about at startup.
    pub unresolved: Vec<String>,
}

/// Fill every secret field that `raw` (the same document, untyped) gives as
/// `X_env` / `X_file`. An indirection that cannot be resolved is a load
/// error listing every bad field, unless `reads(path)` says the binary never
/// reads the setting: then it is left as parsed and listed in
/// [`Resolved::unresolved`].
pub(super) fn resolve(
    raw: &Raw,
    config: &mut Config,
    sources: &Sources<'_>,
    reads: &dyn Fn(&str) -> bool,
) -> anyhow::Result<Resolved> {
    let mut resolved = Resolved::default();
    let mut errors = Vec::new();
    visit(config, &mut |path, mut slot| {
        let (parent, field) = match path.rsplit_once('.') {
            Some((parent, field)) => (raw.lookup(parent), field),
            None => (Some(raw), path.as_str()),
        };
        let Some(parent) = parent else {
            return;
        };
        let env_key = format!("{field}_env");
        let file_key = format!("{field}_file");
        let env = parent.get(&env_key);
        let file = parent.get(&file_key);
        if env.is_none() && file.is_none() {
            return;
        }
        // An inline value wins: 6.x never read `X_env` / `X_file`, so a file
        // that has both keeps meaning what it did. The indirection keys stay
        // unknown keys, which the startup check reports as ignored.
        if slot.inline_is_set() {
            return;
        }
        if env.is_some() {
            resolved.used.push(format!("{path}_env"));
        }
        if file.is_some() {
            resolved.used.push(format!("{path}_file"));
        }
        let value = if env.is_some() && file.is_some() {
            Err(format!(
                "{path}: set only one of {field}_env and {field}_file"
            ))
        } else if let Some(env) = env {
            from_env(&path, env, sources)
        } else {
            from_file(&path, file.unwrap_or(&Raw::Other), sources)
        };
        match value {
            Ok(value) => slot.set(value),
            Err(error) if reads(&path) => errors.push(error),
            Err(error) => resolved.unresolved.push(error),
        }
    });
    if errors.is_empty() {
        Ok(resolved)
    } else {
        anyhow::bail!("Failed to resolve config secrets: {}", errors.join("; "))
    }
}

fn from_env(path: &str, name: &Raw, sources: &Sources<'_>) -> Result<String, String> {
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

fn from_file(path: &str, file: &Raw, sources: &Sources<'_>) -> Result<String, String> {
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

/// The document, untyped, as far as the resolver needs it. Unlike
/// `serde_yaml::Value` it never refuses a file the typed parse accepts: a
/// repeated map key is kept (lookups take the last one, as the typed parse
/// does), and scalars other than strings, non-string keys and tags carry no
/// detail.
#[derive(Debug)]
pub(crate) enum Raw {
    Map(Vec<(String, Raw)>),
    Seq(Vec<Raw>),
    Str(String),
    Other,
}

impl Raw {
    fn as_str(&self) -> Option<&str> {
        match self {
            Raw::Str(value) => Some(value),
            _ => None,
        }
    }

    /// The last entry for `key` of a map.
    fn get(&self, key: &str) -> Option<&Raw> {
        match self {
            Raw::Map(entries) => entries.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The map at a dotted path: map keys, and sequence indices where the
    /// value is a sequence.
    fn lookup(&self, path: &str) -> Option<&Raw> {
        path.split('.')
            .try_fold(self, |value, segment| match value {
                Raw::Seq(items) => items.get(segment.parse::<usize>().ok()?),
                Raw::Map(_) => value.get(segment),
                _ => None,
            })
            .filter(|value| matches!(value, Raw::Map(_)))
    }

    /// The string keys of a map (the unknown keys of a block serde_ignored
    /// cannot see into).
    pub(crate) fn into_keys(self) -> Vec<String> {
        match self {
            Raw::Map(entries) => entries.into_iter().map(|(key, _)| key).collect(),
            _ => Vec::new(),
        }
    }
}

impl<'de> Deserialize<'de> for Raw {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(RawVisitor)
    }
}

struct RawVisitor;

impl<'de> Visitor<'de> for RawVisitor {
    type Value = Raw;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any YAML value")
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Raw, E> {
        Ok(Raw::Other)
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Raw, E> {
        Ok(Raw::Other)
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Raw, E> {
        Ok(Raw::Other)
    }

    fn visit_i128<E: de::Error>(self, _: i128) -> Result<Raw, E> {
        Ok(Raw::Other)
    }

    fn visit_u128<E: de::Error>(self, _: u128) -> Result<Raw, E> {
        Ok(Raw::Other)
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Raw, E> {
        Ok(Raw::Other)
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Raw, E> {
        Ok(Raw::Str(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Raw, E> {
        Ok(Raw::Str(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Raw, E> {
        Ok(Raw::Other)
    }

    fn visit_none<E: de::Error>(self) -> Result<Raw, E> {
        Ok(Raw::Other)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Raw, D::Error> {
        Raw::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Raw, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Raw::Seq(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Raw, A::Error> {
        let mut entries = Vec::new();
        while let Some(key) = map.next_key::<Raw>()? {
            let value: Raw = map.next_value()?;
            if let Raw::Str(key) = key {
                entries.push((key, value));
            }
        }
        Ok(Raw::Map(entries))
    }

    /// A tagged node (`!tag value`): its value, the tag dropped.
    fn visit_enum<A: de::EnumAccess<'de>>(self, data: A) -> Result<Raw, A::Error> {
        let (IgnoredAny, variant) = data.variant()?;
        de::VariantAccess::newtype_variant(variant)
    }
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
        load_for(None, text, env, files)
    }

    fn load_for(
        program: Option<Program>,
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
            program,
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
  internal_token_env: TOKEN
  internal_token_file: /token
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
            "backend.internal_token: set only one of internal_token_env and internal_token_file",
            "backend.sekai_user_jwt_signing_key_env: environment variable UNSET is not set",
            "registry.token_env: environment variable EMPTY is empty",
            "registry.state_dsn_file: cannot read /missing",
            "registry.subscribers.0.token_file: /empty is empty",
            "redis.password_env must name an environment variable",
        ] {
            assert!(error.contains(expected), "{expected}\n{error}");
        }
        assert!(error.starts_with("Failed to resolve config secrets: "));
        assert!(!error.contains("env-secret"));
    }

    /// A 6.x file that has an inline secret and a leftover `_file` / `_env`
    /// next to it (6.x ignored both) keeps its meaning: the inline value is
    /// used, nothing is read, and the indirection keys are reported as
    /// ignored keys instead of stopping the program.
    #[test]
    fn an_inline_secret_wins_over_leftover_indirections() {
        let file = load_with(
            r#"
backend:
  internal_token: inline-token
  internal_token_env: UNSET
servers:
  jp:
    aes_key_hex: 00112233445566778899aabbccddeeff
    aes_key_hex_file: /missing/key
    aes_iv_hex: ffeeddccbbaa99887766554433221100
    aes_iv_hex_file: /missing/iv
"#,
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(file.config.backend.internal_token, "inline-token");
        let jp = &file.config.servers[&ServerRegion::Jp];
        assert_eq!(jp.aes_key_hex, "00112233445566778899aabbccddeeff");
        assert_eq!(jp.aes_iv_hex, "ffeeddccbbaa99887766554433221100");
        assert!(file.unresolved_secrets.is_empty());
        for key in [
            "backend.internal_token_env",
            "servers.jp.aes_key_hex_file",
            "servers.jp.aes_iv_hex_file",
        ] {
            assert!(
                file.unknown_keys.iter().any(|k| k == key),
                "{key}: {:?}",
                file.unknown_keys
            );
        }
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
                "auth.hydra.introspection.token",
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

    /// The README's flow: one file for the API and master_registry, the
    /// signing key exported only into the API's container.
    #[test]
    fn a_secret_of_another_binary_is_left_unset_with_a_warning() {
        let text = r#"
backend:
  sekai_user_jwt_signing_key_env: HARUKI_SEKAI_JWT_SIGNING_KEY
  internal_token_file: /run/secrets/internal
database: {enabled: true, dsn_file: /run/secrets/users-dsn}
registry: {token_env: REGISTRY_TOKEN}
"#;
        let files = [("/run/secrets/internal", "internal\n")];
        // The registry: the JWT key and the users DSN are not its settings.
        let file = load_for(
            Some(Program::Registry),
            text,
            &[("REGISTRY_TOKEN", "registry-token")],
            &files,
        )
        .unwrap();
        assert!(file.unknown_keys.is_empty(), "{:?}", file.unknown_keys);
        assert_eq!(
            file.unresolved_secrets,
            [
                "backend.sekai_user_jwt_signing_key_env: environment variable \
                 HARUKI_SEKAI_JWT_SIGNING_KEY is not set",
                "database.dsn_file: cannot read /run/secrets/users-dsn: not found",
            ]
        );
        let config = &file.config;
        assert_eq!(config.backend.sekai_user_jwt_signing_key, "");
        assert_eq!(config.database.dsn, "");
        assert_eq!(config.backend.internal_token, "internal");
        assert_eq!(config.registry.token, "registry-token");
        // A secret the registry reads still stops it.
        let error = load_for(Some(Program::Registry), text, &[], &files)
            .unwrap_err()
            .to_string();
        assert!(error.contains("registry.token_env"), "{error}");
        assert!(!error.contains("sekai_user_jwt_signing_key"), "{error}");

        // The API reads both, and tools (no program) read everything.
        for program in [Some(Program::Api), None] {
            let error = load_for(
                program,
                text,
                &[("REGISTRY_TOKEN", "registry-token")],
                &files,
            )
            .unwrap_err()
            .to_string();
            assert!(
                error.contains("backend.sekai_user_jwt_signing_key_env")
                    && error.contains("database.dsn_file"),
                "{program:?}: {error}"
            );
        }
        // The API does not read the registry's token.
        let file = load_for(
            Some(Program::Api),
            text,
            &[("HARUKI_SEKAI_JWT_SIGNING_KEY", "jwt")],
            &[
                ("/run/secrets/internal", "internal"),
                ("/run/secrets/users-dsn", "postgres://h/users"),
            ],
        )
        .unwrap();
        assert_eq!(file.config.backend.sekai_user_jwt_signing_key, "jwt");
        assert_eq!(
            file.unresolved_secrets,
            ["registry.token_env: environment variable REGISTRY_TOKEN is not set"]
        );
        // A conflict in an unread setting is downgraded the same way, and its
        // keys are still not unknown.
        let file = load_for(
            Some(Program::Relay),
            "backend: {internal_token_env: T, internal_token_file: /t}\negress_relay: {listen: '10.0.0.1:9996', token_env: R, allow_hosts: [h]}\n",
            &[("R", "relay")],
            &[],
        )
        .unwrap();
        assert!(file.unknown_keys.is_empty(), "{:?}", file.unknown_keys);
        assert_eq!(file.unresolved_secrets.len(), 1);
        assert!(file.unresolved_secrets[0].contains("set only one of"));
        assert_eq!(file.config.backend.internal_token, "");
        // The relay's metrics token is best effort: resolved when it can be,
        // a warning (and /metrics 404) when it cannot, never a load error.
        let relay = "egress_relay: {listen: '10.0.0.1:9996', token: r, allow_hosts: [h]}\n";
        let file = load_for(
            Some(Program::Relay),
            &format!("backend: {{internal_tokens: {{metrics_env: M}}}}\n{relay}"),
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(file.unresolved_secrets.len(), 1);
        assert_eq!(file.config.backend.internal_tokens.metrics, "");
        let file = load_for(
            Some(Program::Relay),
            &format!("backend: {{internal_tokens: {{metrics_env: M}}}}\n{relay}"),
            &[("M", "scrape")],
            &[],
        )
        .unwrap();
        assert!(file.unresolved_secrets.is_empty());
        assert_eq!(file.config.backend.internal_tokens.metrics, "scrape");
    }

    #[test]
    fn each_binary_reads_its_own_secrets() {
        let reading = |program, paths: &[&str]| {
            paths
                .iter()
                .map(|path| reads(program, path))
                .collect::<Vec<_>>()
        };
        let paths = [
            "proxy",
            "backend.sekai_user_jwt_signing_key",
            "backend.internal_token",
            "backend.internal_tokens.metrics",
            "backend.internal_tokens.game_relay",
            "database.dsn",
            "master_database.dsn",
            "redis.password",
            "git.password",
            "asset_updater_servers.0.authorization",
            "servers.cn.aes_key_hex",
            "servers.cn.upstreams.0.token",
            "servers.cn.egress.1.url",
            "servers.cn.account_sync.peers.0.token",
            "servers.cn.master_sync.source_token",
            "servers.cn.master_sync.notify.0.token",
            "servers.cn.master_remote_source.token",
            "registry.token",
            "ingest.targets.0.dsn",
            "egress_relay.token",
        ];
        #[rustfmt::skip]
        let expected = [
            // proxy, jwt, internal, metrics, game_relay, users dsn, master dsn, redis, git,
            // asset updater, aes, upstream, egress, account sync, source, notify, remote,
            // registry, ingest, relay
            (Program::Api, [true, true, true, true, true, true, true, true, true,
                true, true, true, true, true, true, true, true, false, false, false]),
            (Program::Registry, [true, false, true, true, true, false, true, false, true,
                false, false, false, false, false, true, true, false, true, false, false]),
            (Program::Ingest, [false, false, true, true, false, false, true, false, false,
                false, false, false, false, false, false, false, false, false, true, false]),
            (Program::Relay, [false, false, false, false, false, false, false, false, false,
                false, false, false, false, false, false, false, false, false, false, true]),
        ];
        for (program, expected) in expected {
            assert_eq!(reading(program, &paths), expected, "{}", program.name());
        }
    }

    /// The second, untyped read only happens for a file with an indirection
    /// key, and even then never refuses what the typed parse accepts: a
    /// repeated key resolves to its last value, as in the typed parse.
    #[test]
    fn repeated_keys_never_stop_the_indirection_pass() {
        let file = load_with(
            r#"
backend:
  ssl: false
  ssl: true
  internal_token_env: FIRST
  internal_token_env: SECOND
servers:
  jp: {aes_key_hex: "00"}
  jp:
    aes_key_hex_env: JP_KEY
    headers: {A: x, A: y}
"#,
            &[("SECOND", "second"), ("JP_KEY", "jp-key")],
            &[],
        )
        .unwrap();
        assert_eq!(file.config.backend.internal_token, "second");
        let jp = &file.config.servers[&ServerRegion::Jp];
        assert_eq!(jp.aes_key_hex, "jp-key");
        assert_eq!(jp.headers["A"], "y");
        assert_eq!(file.unknown_keys, ["backend.ssl"]);
    }

    /// Tags, non-string keys and scalars of every kind do not trip the
    /// untyped read.
    #[test]
    fn the_untyped_read_takes_any_yaml() {
        let raw: Raw = serde_yaml::from_str(
            "a: !custom {b_env: X}\n1: one\nc: [1, 2.5, true, ~, !t s]\nd: {e_env: VAR}\n",
        )
        .unwrap();
        assert_eq!(
            raw.lookup("d").unwrap().get("e_env").unwrap().as_str(),
            Some("VAR")
        );
        assert_eq!(
            raw.lookup("a").unwrap().get("b_env").unwrap().as_str(),
            Some("X")
        );
        assert!(raw.lookup("c").is_none(), "a sequence is no parent");
        assert!(raw.get("1").is_none(), "non-string keys are dropped");
    }
}
