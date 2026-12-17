//! A binary that runs a deprecated feature says so once at startup, with the
//! migration page, and otherwise behaves as before (docs/deprecations.md).

use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DOC: &str = "https://github.com/Team-Haruki/Haruki-Sekai-API/blob/main/docs/deprecations.md";

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "haruki-deprecations-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run `bin` with `config` until it exits (60 s at most); its exit status
/// and everything it printed.
fn run(bin: &str, dir: &Path, config: &str) -> (std::process::ExitStatus, String) {
    let file = dir.join("haruki-sekai-configs.yaml");
    std::fs::write(&file, config).unwrap();
    let mut child = Command::new(bin)
        .current_dir(dir)
        .env("CONFIG_PATH", &file)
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
            panic!("{bin} kept running");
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
    (status, output)
}

/// run_ingest warns before anything else, then fails as it always did
/// without a master database.
#[test]
fn run_ingest_warns_that_it_is_deprecated() {
    let dir = temp_dir("run-ingest");
    let (status, output) = run(
        env!("CARGO_BIN_EXE_run_ingest"),
        &dir,
        "backend: {}\nmaster_database: {enabled: false}\n",
    );
    assert!(!status.success(), "{output}");
    assert!(
        output.contains("Deprecated: run_ingest: run_ingest is deprecated"),
        "{output}"
    );
    assert!(
        output.contains(&format!("{DOC}#in-sync-ingest-and-run_ingest")),
        "{output}"
    );
    assert!(
        output.contains("master_database.enabled is false in the selected config"),
        "{output}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A registry on JSON files with the fs blob store warns about both, once
/// each, before it gets to its listener (taken here, so it exits).
#[test]
fn registry_on_files_warns_about_its_state_and_blob_store() {
    let dir = temp_dir("registry");
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let state = dir.join("state").to_string_lossy().into_owned();
    let config = format!(
        "backend: {{}}\nregistry:\n  host: 127.0.0.1\n  port: {port}\n  state_dir: \"{state}\"\n  \
         music_metas: {{enabled: false}}\n"
    );
    let (status, output) = run(env!("CARGO_BIN_EXE_master_registry"), &dir, &config);
    assert!(!status.success(), "{output}");
    for setting in ["registry.state_dsn", "registry.blob_store"] {
        let line = format!("Deprecated: {setting}: ");
        assert_eq!(output.matches(&line).count(), 1, "{setting}: {output}");
    }
    assert!(
        output.contains(&format!("{DOC}#registry-file-state-and-fs-blob-store")),
        "{output}"
    );
    drop(taken);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The single-node alternative (SQLite state, content in it) warns about
/// nothing.
#[test]
fn registry_on_sqlite_warns_about_nothing() {
    let dir = temp_dir("registry-sqlite");
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let state = dir.join("state").to_string_lossy().into_owned();
    let db = dir.join("state.db").to_string_lossy().into_owned();
    let config = format!(
        "backend: {{}}\nregistry:\n  host: 127.0.0.1\n  port: {port}\n  state_dir: \"{state}\"\n  \
         state_dsn: \"sqlite://{db}?mode=rwc\"\n  blob_store: pg\n  music_metas: {{enabled: false}}\n"
    );
    let (status, output) = run(env!("CARGO_BIN_EXE_master_registry"), &dir, &config);
    assert!(!status.success(), "{output}");
    assert!(output.contains("Registry blob store: Pg"), "{output}");
    assert!(!output.contains("Deprecated"), "{output}");
    drop(taken);
    std::fs::remove_dir_all(dir).unwrap();
}
