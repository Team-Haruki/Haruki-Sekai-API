//! A listen address the API cannot use (malformed, or not assigned to the
//! host yet, like a tailnet IP before tailscale is up) must stop the binary
//! before any account logs in. Otherwise a restart policy turns the bad value
//! into a login round on every restart: the relogin storm behind the
//! 2026-11 CN 403 incidents.

use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const KEY: &str = "00112233445566778899aabbccddeeff";
const IV: &str = "ffeeddccbbaa99887766554433221100";

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "haruki-startup-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(dir.join("accounts")).unwrap();
    std::fs::create_dir_all(dir.join("master")).unwrap();
    dir
}

/// A "game server" that only counts connections: any login attempt reaches
/// it first.
fn counting_game_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (url, hits)
}

/// A node with one JP account that would log in at startup.
fn write_config(dir: &Path, game_url: &str, port: u16, internal_listen: &str) -> PathBuf {
    std::fs::write(
        dir.join("version.json"),
        r#"{"appVersion":"1","appHash":"h","dataVersion":"d","assetVersion":"a"}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("accounts/account.json"),
        r#"{"userId":"1","deviceId":"device","credential":"credential"}"#,
    )
    .unwrap();
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let config = format!(
        r#"backend:
  host: 127.0.0.1
  port: {port}
  internal_token: secret
  internal_listen: "{internal_listen}"
servers:
  jp:
    enabled: true
    api_url: "{game_url}"
    aes_key_hex: "{KEY}"
    aes_iv_hex: "{IV}"
    account_dir: "{accounts}"
    version_path: "{version}"
    master_dir: "{master}"
"#,
        accounts = path("accounts"),
        version = path("version.json"),
        master = path("master"),
    );
    let file = dir.join("haruki-sekai-configs.yaml");
    std::fs::write(&file, config).unwrap();
    file
}

#[test]
fn unusable_internal_listen_fails_before_any_login() {
    // The overlap case never binds: the check runs before any socket does.
    for (tag, port, internal_listen, expected) in [
        ("noport", 0, "100.64.0.1", "not an ip:port"),
        ("overlap", 39999, "127.0.0.1:39999", "overlaps"),
        // 192.0.2.0/24 (TEST-NET-1) is never assigned to a host.
        (
            "foreign",
            0,
            "192.0.2.1:9990",
            "backend.internal_listen 192.0.2.1:9990",
        ),
    ] {
        let dir = temp_dir(tag);
        let (game_url, hits) = counting_game_server();
        let config = write_config(&dir, &game_url, port, internal_listen);
        let mut child = Command::new(env!("CARGO_BIN_EXE_haruki-sekai-api"))
            .current_dir(&dir)
            .env("CONFIG_PATH", &config)
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                child.kill().ok();
                panic!("{tag}: the API kept running with internal_listen '{internal_listen}'");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut output = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        assert!(!status.success(), "{tag}: {output}");
        assert!(output.contains(expected), "{tag}: {output}");
        assert!(
            !output.contains("Initializing client"),
            "{tag}: no client was initialised: {output}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0, "{tag}: nothing logged in");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
