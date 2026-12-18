use super::*;
use crate::config::secrets::Sources;

/// A loaded config with every `_env` variable set to `env-value` and no
/// readable files.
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

fn problems(text: &str, program: Program) -> Vec<String> {
    load(text)
        .config
        .validate(program)
        .into_iter()
        .map(|p| p.to_string())
        .collect()
}

fn paths(text: &str, program: Program) -> Vec<String> {
    load(text)
        .config
        .validate(program)
        .into_iter()
        .map(|p| p.path)
        .collect()
}

const EXAMPLE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/haruki-sekai-configs.example.yaml"
));
const PRIMARY: &str = include_str!("../../testdata/config/primary.yaml");
const STANDBY: &str = include_str!("../../testdata/config/standby.yaml");
const REGISTRY: &str = include_str!("../../testdata/config/registry.yaml");
const INGEST: &str = include_str!("../../testdata/config/ingest.yaml");
const RELAY: &str = include_str!("../../testdata/config/relay.yaml");

fn roles(text: &str) -> Vec<(ServerRegion, ServeRole, MasterRole)> {
    let file = load(text);
    file.config
        .sorted_servers()
        .into_iter()
        .map(|(region, server)| (region, server.inferred_serve(), server.inferred_master()))
        .collect()
}

/// The shipped template passes every check of every binary that reads it,
/// with no key left over: operators start from it. The one exception is the
/// empty signing key it ships (it starts without any variable exported, in
/// open mode, as it always has), which the API reports.
#[test]
fn the_example_config_has_no_problem_and_no_unknown_key() {
    let file = load(EXAMPLE);
    assert!(file.unknown_keys.is_empty(), "{:?}", file.unknown_keys);
    assert!(file.unresolved_secrets.is_empty());
    assert_eq!(file.config.backend.sekai_user_jwt_signing_key, "");
    assert_eq!(
        paths(EXAMPLE, Program::Api),
        ["backend.sekai_user_jwt_signing_key"]
    );
    for program in [Program::Registry, Program::Ingest] {
        assert_eq!(
            file.config.validate(program),
            Vec::<ConfigProblem>::new(),
            "{}",
            program.name()
        );
    }
    assert!(!file.config.strict_config);
    // It loads from the real process environment and files: no secret
    // indirection that needs a variable.
    let plain = Config::from_yaml(EXAMPLE).unwrap();
    assert!(plain.unknown_keys.is_empty(), "{:?}", plain.unknown_keys);
}

/// The production nodes' configs (reconstructed in src/testdata/config) pass
/// with zero problems and no unknown key, and their regions take the roles
/// they run today.
#[test]
fn production_shaped_configs_have_no_problem() {
    for (name, text, program) in [
        ("primary", PRIMARY, Program::Api),
        ("standby", STANDBY, Program::Api),
        ("registry", REGISTRY, Program::Registry),
        ("ingest", INGEST, Program::Ingest),
        ("relay", RELAY, Program::Relay),
    ] {
        let file = load(text);
        assert!(
            file.unknown_keys.is_empty(),
            "{name}: {:?}",
            file.unknown_keys
        );
        assert_eq!(
            file.config.validate(program),
            Vec::<ConfigProblem>::new(),
            "{name}"
        );
        assert!(file.startup_check(program).is_ok(), "{name}");
    }

    let all = |serve, master| {
        ServerRegion::ALL
            .into_iter()
            .map(|region| (region, serve, master))
            .collect::<Vec<_>>()
    };
    // `ServerRegion::ALL` is in the order `sorted_servers` returns.
    assert_eq!(roles(PRIMARY), all(ServeRole::Account, MasterRole::Owner));
    assert_eq!(roles(STANDBY), all(ServeRole::Standby, MasterRole::None));
    assert_eq!(roles(REGISTRY), all(ServeRole::None, MasterRole::Syncer));
}

/// Declaring the roles a config already runs changes nothing.
#[test]
fn declaring_the_inferred_roles_adds_no_problem() {
    let declared = STANDBY.replace(
        "    account_sync:\n      receive: true",
        "    serve: standby\n    master: none\n    account_sync:\n      receive: true",
    );
    let file = load(&declared);
    assert!(file
        .config
        .servers
        .values()
        .all(|s| s.serve == Some(ServeRole::Standby) && s.master == Some(MasterRole::None)));
    assert_eq!(file.config.validate(Program::Api), Vec::new());
    let roles = file.config.servers[&ServerRegion::Jp].roles();
    assert_eq!(
        roles.describe(),
        "serve standby (declared), master none (declared)"
    );
}

#[test]
fn a_declared_role_that_disagrees_is_a_problem_and_changes_nothing() {
    let yaml = r#"
backend: {}
servers:
  jp:
    serve: router_only
    master: syncer
    enabled: true
    api_url: "https://jp.game.example"
    aes_key_hex: "00112233445566778899aabbccddeeff"
    aes_iv_hex: "ffeeddccbbaa99887766554433221100"
    account_dir: "/accounts"
"#;
    let file = load(yaml);
    let jp = &file.config.servers[&ServerRegion::Jp];
    assert_eq!(
        jp.inferred_serve(),
        ServeRole::Account,
        "the legacy fields decide"
    );
    assert_eq!(jp.inferred_master(), MasterRole::None);
    assert_eq!(
        jp.roles().describe(),
        "serve account (inferred; the declared router_only does not match), \
         master none (inferred; the declared syncer does not match)"
    );
    let found = problems(yaml, Program::Api);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].starts_with(
        "servers.jp.serve: declared router_only, but the other settings make this region account"
    ));
    assert!(found[0].contains("router_only needs enabled: false"));
    assert!(found[1].starts_with("servers.jp.master: declared syncer"));
}

#[test]
fn roles_are_inferred_from_the_legacy_fields_as_the_api_runs_them() {
    let server = |yaml: &str| -> ServerConfig { serde_yaml::from_str(yaml).unwrap() };
    for (yaml, serve, master) in [
        ("{}", ServeRole::None, MasterRole::None),
        ("{enabled: true}", ServeRole::Account, MasterRole::None),
        (
            "{enabled: true, account_sync: {receive: true}}",
            ServeRole::Standby,
            MasterRole::None,
        ),
        (
            "{enabled: true, account_sync: {receive: true}, account_provider: {kind: external, \
             base_url: 'http://p', group: g, token_env: T, account_keys: [a]}}",
            ServeRole::Account,
            MasterRole::None,
        ),
        (
            "{upstreams: [{url: 'http://peer:9999'}]}",
            ServeRole::RouterOnly,
            MasterRole::None,
        ),
        (
            "{account_sync: {receive: true}}",
            ServeRole::None,
            MasterRole::None,
        ),
        (
            "{enabled: true, enable_master_updater: true, master_updater_cron: '7 * * * * *'}",
            ServeRole::Account,
            MasterRole::Owner,
        ),
        (
            "{enabled: true, enable_master_updater: true}",
            ServeRole::Account,
            MasterRole::None,
        ),
        (
            "{enabled: true, master_updater_cron: '7 * * * * *'}",
            ServeRole::Account,
            MasterRole::None,
        ),
        (
            "{enable_master_updater: true, master_updater_cron: '7 * * * * *'}",
            ServeRole::None,
            MasterRole::None,
        ),
        (
            "{enable_master_updater: true, master_updater_cron: '7 * * * * *', \
             master_remote_source: {url: 'http://peer:9999'}}",
            ServeRole::None,
            MasterRole::RemoteProducer,
        ),
        (
            "{enabled: true, enable_master_updater: true, master_updater_cron: '7 * * * * *', \
             master_remote_source: {url: 'http://peer:9999'}}",
            ServeRole::Account,
            MasterRole::Owner,
        ),
        (
            "{master_sync: {source_url: 'http://owner:9999'}}",
            ServeRole::None,
            MasterRole::Syncer,
        ),
        (
            "{enabled: true, enable_master_updater: true, master_updater_cron: '7 * * * * *', \
             master_sync: {source_url: 'http://owner:9999'}}",
            ServeRole::Account,
            MasterRole::Owner,
        ),
    ] {
        let server = server(yaml);
        assert_eq!(
            (server.inferred_serve(), server.inferred_master()),
            (serve, master),
            "{yaml}"
        );
    }
}

/// An enabled JP region with everything its client needs, for the checks
/// below to add one fault at a time.
const JP_ACCOUNT: &str = r#"
    enabled: true
    api_url: "https://jp.game.example"
    aes_key_hex: "00112233445566778899aabbccddeeff"
    aes_iv_hex: "ffeeddccbbaa99887766554433221100"
    account_dir: "/accounts"
    master_dir: "/master"
    version_path: "/version.json""#;

fn api_config(jp_extra: &str) -> String {
    format!("backend: {{}}\nservers:\n  jp:{JP_ACCOUNT}\n{jp_extra}")
}

#[test]
fn each_region_fault_is_reported_at_its_setting() {
    assert_eq!(paths(&api_config(""), Program::Api), Vec::<String>::new());
    for (extra, expected) in [
        // A standby that also produces: every run logs in with the pushed accounts.
        (
            "    account_sync: {receive: true}\n    upstreams: [{url: 'http://10.0.0.1:9999', priority: -1}]\n    enable_master_updater: true\n    master_updater_cron: '7 * * * * *'",
            vec!["servers.jp.enable_master_updater"],
        ),
        // Producer and syncer on one region.
        (
            "    enable_master_updater: true\n    master_updater_cron: '7 * * * * *'\n    master_sync: {source_url: 'http://10.0.0.1:9999'}",
            vec!["servers.jp.master_sync.source_url"],
        ),
        // An invalid cron (5 fields) on a running producer and a syncer poll.
        (
            "    enable_master_updater: true\n    master_updater_cron: '* * * * *'",
            vec!["servers.jp.master_updater_cron"],
        ),
        // A standby without its master ranked above itself, pushing on.
        (
            "    account_sync:\n      receive: true\n      peers: [{url: 'http://10.0.0.2:9999'}]\n    upstreams: [{url: 'http://10.0.0.1:9999', priority: 10}]",
            vec!["servers.jp.upstreams", "servers.jp.account_sync.peers"],
        ),
        (
            "    account_sync: {receive: true}",
            vec!["servers.jp.upstreams"],
        ),
        // A remote source next to local accounts is no problem: the remote
        // producer takes over when the region's client fails to start.
        (
            "    enable_master_updater: true\n    master_updater_cron: '7 * * * * *'\n    master_remote_source: {url: 'http://10.0.0.1:9999'}",
            vec![],
        ),
        // Tokens in clear to a public address.
        (
            "    upstreams: [{url: 'http://203.0.113.7:9999'}]\n    egress: [{url: 'http://relay:secret@198.51.100.1:9996'}, {url: 'https://203.0.113.8:9996'}, {url: 'http://relay.example:9996'}]",
            vec!["servers.jp.upstreams.0.url", "servers.jp.egress.0.url"],
        ),
        // External provider on a CP region.
        (
            "    account_provider: {kind: external, base_url: 'http://10.0.0.3', group: g, token_env: T, account_keys: [a]}",
            vec!["servers.jp.account_provider"],
        ),
    ] {
        assert_eq!(
            paths(&api_config(extra), Program::Api),
            expected,
            "{extra}"
        );
    }
}

#[test]
fn a_clear_text_token_never_logs_the_url() {
    let found = problems(
        &api_config("    egress: [{url: 'http://relay:secret@198.51.100.1:9996'}]"),
        Program::Api,
    );
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("198.51.100.1"), "{}", found[0]);
    assert!(!found[0].contains("secret"), "{}", found[0]);
}

#[test]
fn client_settings_of_an_enabled_region_are_checked() {
    let yaml = r#"
backend: {}
servers:
  jp:
    enabled: true
    aes_key_hex: "0011"
    aes_iv_hex: "ffeeddccbbaa99887766554433221100"
    master_aes_key_hex: "00112233445566778899aabbccddeeff"
  cn:
    enabled: true
    api_url: "https://cn.game.example"
    aes_key_hex: "00112233445566778899aabbccddeeff"
    aes_iv_hex: "ffeeddccbbaa99887766554433221100"
    account_provider:
      kind: external
      base_url: "not a url"
      group: " "
      token_env: T
      token_file: /run/secrets/t
      account_keys: [a, a]
  tw:
    enable_master_updater: true
    master_updater_cron: "7 * * * * *"
    master_remote_source: {url: "http://10.0.0.1:9999"}
    master_dir: /m
    version_path: /v
"#;
    assert_eq!(
        paths(yaml, Program::Api),
        [
            "servers.jp.api_url",
            "servers.jp.aes_key_hex",
            "servers.jp.master_aes_key_hex",
            "servers.jp.account_dir",
            "servers.tw.aes_key_hex",
            "servers.cn.account_provider.base_url",
            "servers.cn.account_provider.group",
            "servers.cn.account_provider.account_keys",
            "servers.cn.account_provider.token_env",
        ]
    );
}

#[test]
fn producer_and_syncer_need_their_directories() {
    let yaml = r#"
backend: {}
servers:
  en:
    enable_master_updater: true
    master_updater_cron: "7 * * * * *"
    master_remote_source: {url: "http://10.0.0.1:9999"}
    aes_key_hex: "00112233445566778899aabbccddeeff"
    aes_iv_hex: "ffeeddccbbaa99887766554433221100"
  kr:
    master_sync:
      source_url: "http://10.0.0.1:9999"
      poll_cron: "every minute"
"#;
    assert_eq!(
        paths(yaml, Program::Api),
        [
            "servers.en.master_dir",
            "servers.en.version_path",
            "servers.kr.master_dir",
            "servers.kr.version_path",
            "servers.kr.master_sync.poll_cron",
        ]
    );
    assert_eq!(
        paths(yaml, Program::Registry),
        [
            "servers.kr.master_dir",
            "servers.kr.version_path",
            "servers.kr.master_sync.poll_cron",
        ]
    );
}

#[test]
fn half_configured_auth_runs_open_and_is_a_problem() {
    for (yaml, expected) in [
        ("backend: {}", vec![]),
        (
            "backend: {sekai_user_jwt_signing_key: k}\ndatabase: {enabled: true, dsn: 'postgres://h/d'}",
            vec![],
        ),
        (
            "backend: {}\ndatabase: {enabled: true, dsn: 'postgres://h/d'}",
            vec!["backend.sekai_user_jwt_signing_key"],
        ),
        (
            "backend: {sekai_user_jwt_signing_key: k}",
            vec!["database.enabled"],
        ),
        (
            "backend: {sekai_user_jwt_signing_key: k}\ndatabase: {enabled: true}\nmaster_database: {enabled: true}",
            vec!["database.dsn", "master_database.dsn"],
        ),
    ] {
        assert_eq!(paths(yaml, Program::Api), expected, "{yaml}");
        // The users database is the API's alone.
        assert!(!paths(yaml, Program::Registry).contains(&"database.enabled".to_string()));
    }
}

/// With `auth.simple_jwt.enabled` set the legacy half-configured warnings
/// do not apply (an enabled but unusable scheme is a startup error instead,
/// `Config::auth_settings`), and with Hydra on a half-configured simple JWT
/// is not open mode.
#[test]
fn explicit_auth_switches_replace_the_legacy_warnings() {
    for yaml in [
        "backend: {sekai_user_jwt_signing_key: k}\nauth: {simple_jwt: {enabled: false}}",
        "backend: {}\ndatabase: {enabled: true, dsn: 'postgres://h/d'}\nauth: {simple_jwt: {enabled: false}}",
    ] {
        assert_eq!(paths(yaml, Program::Api), Vec::<String>::new(), "{yaml}");
    }
    let hydra = "backend: {sekai_user_jwt_signing_key: k}\nauth: {hydra: {enabled: true, issuer: 'https://p/', audience: a}}";
    let found = problems(hydra, Program::Api);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("database.enabled: "), "{found:?}");
    assert!(
        found[0].contains("only Hydra tokens are accepted"),
        "{found:?}"
    );
    assert!(!found[0].contains("open mode"), "{found:?}");
}

/// The production nodes keep simple JWT on, derived as before (their files
/// have no `auth` section).
#[test]
fn production_shaped_api_configs_keep_simple_jwt() {
    for (name, text) in [("primary", PRIMARY), ("standby", STANDBY)] {
        let settings = load(text).config.auth_settings().unwrap();
        assert!(settings.simple_jwt.is_some(), "{name}");
        assert!(settings.hydra.is_none(), "{name}");
        assert!(settings.simple_jwt_derived, "{name}");
    }
}

#[test]
fn registry_ingest_and_relay_sections_are_checked_for_their_binary() {
    let yaml = r#"
backend: {}
registry:
  blob_store: pg
  music_metas: {cron: "0 */30 * * *"}
  subscribers: [{url: "http://203.0.113.9:9997"}]
ingest:
  registry_url: "http://127.0.0.1:9998"
  reconcile_cron: "nope"
  targets: [{name: main, dsn: "postgres://h/d"}]
egress_relay:
  listen: "0.0.0.0:9996"
  token: ""
"#;
    assert_eq!(
        paths(yaml, Program::Registry),
        [
            "registry.blob_store",
            "registry.music_metas.cron",
            "registry.subscribers.0.url",
        ]
    );
    assert_eq!(paths(yaml, Program::Ingest), ["ingest.reconcile_cron"]);
    // Trimmed as the timer reads it: blank disables it, spaces around a
    // valid cron are fine.
    for cron in ["\" \"", "\" 0 */5 * * * * \""] {
        let yaml = format!(
            "backend: {{}}\ningest:\n  registry_url: \"http://127.0.0.1:9998\"\n  reconcile_cron: {cron}\n  targets: [{{name: main, dsn: \"postgres://h/d\"}}]\n"
        );
        assert_eq!(
            paths(&yaml, Program::Ingest),
            Vec::<String>::new(),
            "{cron}"
        );
    }
    assert_eq!(
        paths(yaml, Program::Relay),
        [
            "egress_relay.listen",
            "egress_relay.token",
            "egress_relay.allow_hosts",
        ]
    );
    // Sections of other binaries never count against the API.
    assert_eq!(paths(yaml, Program::Api), Vec::<String>::new());
    assert_eq!(paths("backend: {}", Program::Ingest), ["ingest"]);
    assert_eq!(paths("backend: {}", Program::Relay), ["egress_relay"]);
    assert_eq!(
        paths(
            "backend: {}\negress_relay: {listen: 'relay:9996', token: t, allow_hosts: [h]}",
            Program::Relay
        ),
        ["egress_relay.listen"]
    );
}

/// In a container the relay listens on the unspecified address and the
/// runtime publishes the port: that is not a problem there. A public
/// address is one everywhere, and outside a container so is 0.0.0.0.
#[test]
fn a_relay_in_a_container_may_listen_on_the_unspecified_address() {
    let relay = |listen: &str| {
        format!("backend: {{}}\negress_relay: {{listen: '{listen}', token: t, allow_hosts: [h]}}")
    };
    let problems = |yaml: &str, in_container: bool| -> Vec<String> {
        load(yaml)
            .config
            .validate_for(Program::Relay, in_container)
            .into_iter()
            .map(|p| p.path)
            .collect()
    };
    for listen in ["0.0.0.0:9996", "[::]:9996"] {
        assert_eq!(
            problems(&relay(listen), true),
            Vec::<String>::new(),
            "{listen}"
        );
        assert_eq!(
            problems(&relay(listen), false),
            ["egress_relay.listen"],
            "{listen}"
        );
    }
    assert_eq!(
        problems(&relay("203.0.113.9:9996"), true),
        ["egress_relay.listen"]
    );
    assert_eq!(
        problems(&relay("100.64.0.1:9996"), true),
        Vec::<String>::new()
    );

    let reminder = |listen: &str, in_container: bool| {
        load(&relay(listen))
            .config
            .relay_container_reminder(in_container)
    };
    let text = reminder("0.0.0.0:9996", true).unwrap();
    assert!(
        text.contains("0.0.0.0:9996") && text.contains(":9996:9996"),
        "{text}"
    );
    assert!(reminder("[::]:9996", true).is_some());
    assert_eq!(reminder("0.0.0.0:9996", false), None);
    assert_eq!(reminder("100.64.0.1:9996", true), None);
    assert_eq!(reminder("relay:9996", true), None);
    assert_eq!(
        load("backend: {}").config.relay_container_reminder(true),
        None
    );
}

#[test]
fn a_container_is_recognised_by_its_marker_file() {
    let root =
        std::env::temp_dir().join(format!("haruki_container_probe_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("run")).unwrap();
    assert!(!running_in_container(&root));
    std::fs::write(root.join("run/.containerenv"), "").unwrap();
    assert!(running_in_container(&root));
    std::fs::remove_file(root.join("run/.containerenv")).unwrap();
    std::fs::write(root.join(".dockerenv"), "").unwrap();
    assert!(running_in_container(&root));
    std::fs::remove_dir_all(&root).unwrap();
}

/// The existing forwarding-to-standby warning is now a problem like the
/// others (same wording), so strict_config refuses it too.
#[test]
fn forwarding_to_a_standby_is_a_problem() {
    let yaml = api_config(
        "    account_sync:\n      peers: [{url: 'http://10.0.0.4:9999'}]\n    upstreams: [{url: 'http://10.0.0.4:9999/'}]",
    );
    let found = problems(&yaml, Program::Api);
    assert_eq!(
        found,
        [
            "servers.jp.upstreams 'upstream1': points at a node this node pushes the region's \
          accounts to (account_sync.peers): a standby refuses game calls from peers, so this \
          entry can only fail"
        ]
    );
}

#[test]
fn strict_config_turns_problems_into_a_startup_error() {
    let lenient = load("backend: {sekai_user_jwt_signing_key: k}\nservers: {jp: {account_sync: {receive: true}, enabled: true}}");
    assert!(lenient.startup_check(Program::Api).is_ok());
    let strict = load(
        "strict_config: true\nbackend: {sekai_user_jwt_signing_key: k}\nservers: {jp: {account_sync: {receive: true}, enabled: true}}",
    );
    let error = strict.startup_check(Program::Api).unwrap_err().to_string();
    assert!(
        error.starts_with("strict_config: 5 config problem(s) for haruki-sekai-api: "),
        "{error}"
    );
    for path in [
        "database.enabled",
        "servers.jp.upstreams",
        "servers.jp.api_url",
        "servers.jp.aes_key_hex",
        "servers.jp.account_dir",
    ] {
        assert!(error.contains(path), "{path}: {error}");
    }
    // Unknown keys alone never stop a start, strict or not.
    let unknown = load("strict_config: true\nbackend: {ssl: true}\ntypo_section: {}");
    assert_eq!(unknown.unknown_keys, ["backend.ssl", "typo_section"]);
    assert!(unknown.startup_check(Program::Api).is_ok());
}

#[test]
fn crons_are_parsed_like_the_scheduler() {
    for ok in [
        "7 * * * * *",
        "0 */5 * * * *",
        "0 30 1,9,17 * * *",
        "0 0 4 * * Mon",
    ] {
        assert_eq!(cron_problem(ok), None, "{ok}");
    }
    for bad in ["* * * * *", "", "every minute", "61 * * * * *"] {
        let message = cron_problem(bad).unwrap_or_else(|| panic!("{bad} must be refused"));
        assert!(message.contains("not a valid cron expression"), "{message}");
    }
}

#[test]
fn private_addresses_include_tailnet_ranges() {
    for ip in [
        "10.1.2.3",
        "172.16.0.1",
        "192.168.1.1",
        "127.0.0.1",
        "100.64.0.1",
        "100.127.255.254",
        "169.254.1.1",
        "::1",
        "fd7a:115c:a1e0::1",
        "fe80::1",
        "::ffff:10.0.0.1",
    ] {
        assert!(is_private_ip(ip.parse().unwrap()), "{ip}");
    }
    for ip in [
        "0.0.0.0",
        "100.128.0.1",
        "100.63.255.255",
        "203.0.113.1",
        "::",
        "2001:db8::1",
        "::ffff:8.8.8.8",
    ] {
        assert!(!is_private_ip(ip.parse().unwrap()), "{ip}");
    }
    assert_eq!(
        cleartext_public_host("http://user:pw@[2001:db8::1]:80/x"),
        Some("2001:db8::1".to_string())
    );
    assert_eq!(
        cleartext_public_host("http://[fd7a:115c:a1e0::1]:9999"),
        None
    );
    assert_eq!(cleartext_public_host("https://203.0.113.1"), None);
    assert_eq!(cleartext_public_host("http://example.com"), None);
    assert_eq!(cleartext_public_host(""), None);
}

/// `ingest.source: local` reads `servers.<region>.master_dir` and
/// `version_path` for every region a target ingests, and no registry; the registry source needs its
/// URL.
#[test]
fn ingest_source_needs_its_inputs() {
    let local = "backend: {}\nservers:\n  jp: {master_dir: ./m/jp, version_path: ./v/jp.json}\n\
                 ingest:\n  source: local\n  targets: [{name: main, dsn: \"postgres://h/d\", regions: [jp]}]\n";
    assert_eq!(paths(local, Program::Ingest), Vec::<String>::new());
    let two_regions = local.replace("regions: [jp]", "regions: [jp, en]");
    assert_eq!(
        paths(&two_regions, Program::Ingest),
        ["servers.en.master_dir", "servers.en.version_path"]
    );
    let no_version = local.replace(", version_path: ./v/jp.json", "");
    assert_eq!(
        paths(&no_version, Program::Ingest),
        ["servers.jp.version_path"]
    );
    let with_url = local.replace(
        "  source: local\n",
        "  source: local\n  registry_url: \"http://127.0.0.1:9998\"\n",
    );
    assert_eq!(paths(&with_url, Program::Ingest), ["ingest.registry_url"]);
    let registry = local.replace("  source: local\n", "");
    assert_eq!(paths(&registry, Program::Ingest), ["ingest.registry_url"]);
    let explicit = local.replace(
        "  source: local\n",
        "  source: registry\n  registry_url: \"http://127.0.0.1:9998\"\n",
    );
    assert_eq!(paths(&explicit, Program::Ingest), Vec::<String>::new());
}

#[test]
fn a_schema_bundles_directory_is_checked_where_it_is_read() {
    let root = std::env::temp_dir().join(format!("haruki_validate_sets_{}", uuid::Uuid::new_v4()));
    let empty = root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let sets = root.join("sets");
    crate::test_support::write_schema_set(&sets, "6.4.0", "6.4.0", "cn", "a");
    let structures = concat!(env!("CARGO_MANIFEST_DIR"), "/Data/structures");
    let missing = root.join("missing");
    let region = |name: &str, enabled: bool, extra: &str| {
        format!(
            "  {name}:\n    enabled: {enabled}\n    api_url: 'https://game.example'\n    \
             account_dir: /a\n    aes_key_hex: '00112233445566778899aabbccddeeff'\n    \
             aes_iv_hex: 'ffeeddccbbaa99887766554433221100'\n{extra}"
        )
    };
    let yaml = [
        "backend: {}\nservers:\n".to_string(),
        // CP regions ignore it, enabled or not.
        region(
            "jp",
            true,
            &format!("    nuverse_schema_bundles_dir: {sets:?}\n"),
        ),
        region(
            "en",
            false,
            &format!("    nuverse_schema_bundles_dir: {missing:?}\n"),
        ),
        // Missing, and a directory without a set.
        region(
            "tw",
            true,
            &format!("    nuverse_schema_bundles_dir: {missing:?}\n"),
        ),
        region(
            "kr",
            true,
            &format!("    nuverse_schema_bundle_path: {empty:?}\n"),
        ),
        // A usable directory, the committed one through the path, and a
        // region that loads no bundle.
        region(
            "cn",
            true,
            &format!("    nuverse_schema_bundles_dir: {sets:?}\n"),
        ),
    ]
    .concat();
    let found = problems(&yaml, Program::Api);
    assert_eq!(
        paths(&yaml, Program::Api),
        [
            "servers.jp.nuverse_schema_bundles_dir",
            "servers.en.nuverse_schema_bundles_dir",
            "servers.tw.nuverse_schema_bundles_dir",
            "servers.kr.nuverse_schema_bundle_path",
        ],
        "{found:?}"
    );
    assert!(found[0].contains("is ignored"), "{}", found[0]);
    assert!(found[2].contains("does not start"), "{}", found[2]);
    assert!(found[3].contains("holds no bundle set"), "{}", found[3]);
    for extra in [
        format!("    nuverse_schema_bundle_path: {structures:?}\n"),
        format!("    nuverse_schema_bundles_dir: {structures:?}\n"),
        format!("    nuverse_schema_bundles_dir: {sets:?}\n"),
    ] {
        let yaml = format!("backend: {{}}\nservers:\n{}", region("cn", true, &extra));
        assert_eq!(paths(&yaml, Program::Api), Vec::<String>::new(), "{extra}");
    }
    // Not loaded (no client, no producer): not checked.
    let yaml = format!(
        "backend: {{}}\nservers:\n{}",
        region(
            "tw",
            false,
            &format!("    nuverse_schema_bundles_dir: {missing:?}\n")
        )
    );
    assert_eq!(paths(&yaml, Program::Api), Vec::<String>::new());
    std::fs::remove_dir_all(root).unwrap();
}
