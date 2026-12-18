//! The registry and the ingest must not depend on the API surface or the game
//! client: the registry/ingest roles share only `sekai-core` types with them
//! (see AGENTS.md, "Workspace"). A `crate::api` / `crate::client` path in
//! those modules (tests included) re-creates the module cycle that the
//! workspace split removed.

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn registry_and_ingest_do_not_import_the_api_or_the_client() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![src.join("registry.rs"), src.join("ingest.rs")];
    files.retain(|f| f.is_file());
    rust_files(&src.join("registry"), &mut files);
    rust_files(&src.join("ingest"), &mut files);
    assert!(files.len() > 5, "found only {files:?}");
    let forbidden = [
        "crate::api",
        "crate::client",
        "haruki_sekai_api::api",
        "haruki_sekai_api::client",
        "super::super::api",
        "super::super::client",
    ];
    let mut offenders = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for (n, line) in text.lines().enumerate() {
            if forbidden.iter().any(|f| line.contains(f)) {
                offenders.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(offenders.is_empty(), "{}", offenders.join("\n"));
}

/// What differs between CP and Nuverse is a method of
/// `client::protocol::Protocol`; the service never branches on the family
/// itself (`ServerRegion::is_cp_server` stays for library users only).
#[test]
fn the_service_asks_the_protocol_instead_of_branching_on_the_family() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 20, "found only {files:?}");
    let mut offenders = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for (n, line) in text.lines().enumerate() {
            if line.contains("is_cp_server(") {
                offenders.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(offenders.is_empty(), "{}", offenders.join("\n"));
}
