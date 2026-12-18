//! Dependency boundaries of the workspace (AGENTS.md, "Workspace"), checked on
//! the parsed sources and manifests, not on text:
//!
//! - the registry and the ingest never use the API surface or the game client;
//!   the registry reaches the client only through the master syncer, and only
//!   for the region's version identity (the one allowed edge, pinned below);
//! - the service asks the protocol instead of branching on the family;
//! - the leaf crates depend on no other workspace crate but `sekai-core`.
//!
//! Every Rust path the code names is resolved to a crate-absolute module path:
//! `use` trees (groups, renames, globs), paths in expressions, types and
//! patterns, and the tokens of macro calls (`assert!(crate::client::...)`),
//! with `crate::`, `haruki_sekai_api::`, `self::` and `super::` (inline
//! modules included) resolved against the file's module.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};
use syn::visit::Visit;

fn src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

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

/// The module a file under `src/` is (`src/registry/http.rs` ->
/// `registry::http`, `src/registry.rs` -> `registry`, `src/lib.rs` -> the
/// crate root).
fn module_of(file: &Path) -> Vec<String> {
    let relative = file.strip_prefix(src()).unwrap().with_extension("");
    let mut module: Vec<String> = relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if matches!(
        module.last().map(String::as_str),
        Some("mod" | "lib" | "main")
    ) {
        module.pop();
    }
    module
}

/// One path the code names, resolved to the crate root.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Reference {
    path: Vec<String>,
    line: usize,
}

impl Reference {
    fn starts_with(&self, prefix: &[&str]) -> bool {
        self.path.len() >= prefix.len() && self.path.iter().zip(prefix).all(|(a, b)| a == b)
    }

    fn joined(&self) -> String {
        self.path.join("::")
    }
}

/// Resolve `segments` (as written) inside `module`; `None` for a path that
/// is not crate-relative (an extern crate, a local name, `Self`).
fn resolve(module: &[String], segments: &[String]) -> Option<Vec<String>> {
    let (first, rest) = segments.split_first()?;
    let mut base: Vec<String> = match first.as_str() {
        "crate" | "haruki_sekai_api" => Vec::new(),
        "self" => module.to_vec(),
        "super" => {
            let mut base = module.to_vec();
            base.pop()?;
            base
        }
        _ => return None,
    };
    let mut rest = rest;
    if first == "super" {
        while rest.first().is_some_and(|s| s == "super") {
            base.pop()?;
            rest = &rest[1..];
        }
    }
    base.extend(rest.iter().cloned());
    Some(base)
}

/// Collects the crate-relative paths of one file. `with_tests: false` skips
/// every item under `#[cfg(test)]`.
struct Collector {
    module: Vec<String>,
    with_tests: bool,
    found: BTreeSet<Reference>,
}

impl Collector {
    fn record(&mut self, segments: Vec<String>, line: usize) {
        if let Some(path) = resolve(&self.module, &segments) {
            self.found.insert(Reference { path, line });
        }
    }

    fn use_tree(&mut self, prefix: &mut Vec<String>, tree: &syn::UseTree) {
        match tree {
            syn::UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                self.use_tree(prefix, &path.tree);
                prefix.pop();
            }
            syn::UseTree::Name(name) => {
                let mut segments = prefix.clone();
                // `use a::b::{self}` names `a::b`.
                if name.ident != "self" || segments.is_empty() {
                    segments.push(name.ident.to_string());
                }
                self.record(segments, name.ident.span().start().line);
            }
            syn::UseTree::Rename(rename) => {
                let mut segments = prefix.clone();
                if rename.ident != "self" || segments.is_empty() {
                    segments.push(rename.ident.to_string());
                }
                self.record(segments, rename.ident.span().start().line);
            }
            syn::UseTree::Glob(glob) => {
                let mut segments = prefix.clone();
                segments.push("*".to_string());
                self.record(segments, glob.star_token.span.start().line);
            }
            syn::UseTree::Group(group) => {
                for tree in &group.items {
                    self.use_tree(prefix, tree);
                }
            }
        }
    }

    /// Paths spelled out in a macro call's tokens (`ident :: ident ...`).
    fn tokens(&mut self, tokens: TokenStream) {
        let trees: Vec<TokenTree> = tokens.into_iter().collect();
        let mut i = 0;
        while i < trees.len() {
            if let TokenTree::Group(group) = &trees[i] {
                self.tokens(group.stream());
                i += 1;
                continue;
            }
            let TokenTree::Ident(ident) = &trees[i] else {
                i += 1;
                continue;
            };
            let mut segments = vec![ident.to_string()];
            let line = ident.span().start().line;
            let mut j = i + 1;
            while let (Some(TokenTree::Punct(a)), Some(TokenTree::Punct(b)), Some(next)) =
                (trees.get(j), trees.get(j + 1), trees.get(j + 2))
            {
                if a.as_char() != ':' || b.as_char() != ':' {
                    break;
                }
                match next {
                    TokenTree::Ident(next) => segments.push(next.to_string()),
                    _ => break,
                }
                j += 3;
            }
            if segments.len() > 1 {
                self.record(segments, line);
            }
            i = j.max(i + 1);
        }
    }
}

fn is_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<TokenStream>()
                .is_ok_and(|tokens| tokens.to_string() == "test")
    })
}

fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(i) => &i.attrs,
        syn::Item::Enum(i) => &i.attrs,
        syn::Item::ExternCrate(i) => &i.attrs,
        syn::Item::Fn(i) => &i.attrs,
        syn::Item::ForeignMod(i) => &i.attrs,
        syn::Item::Impl(i) => &i.attrs,
        syn::Item::Macro(i) => &i.attrs,
        syn::Item::Mod(i) => &i.attrs,
        syn::Item::Static(i) => &i.attrs,
        syn::Item::Struct(i) => &i.attrs,
        syn::Item::Trait(i) => &i.attrs,
        syn::Item::TraitAlias(i) => &i.attrs,
        syn::Item::Type(i) => &i.attrs,
        syn::Item::Union(i) => &i.attrs,
        syn::Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

impl<'ast> Visit<'ast> for Collector {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if !self.with_tests && is_cfg_test(item_attrs(item)) {
            return;
        }
        syn::visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let attrs = match item {
            syn::ImplItem::Fn(f) => &f.attrs,
            syn::ImplItem::Const(c) => &c.attrs,
            syn::ImplItem::Type(t) => &t.attrs,
            _ => return syn::visit::visit_impl_item(self, item),
        };
        if !self.with_tests && is_cfg_test(attrs) {
            return;
        }
        syn::visit::visit_impl_item(self, item);
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        // An inline module is a module of its own for `self` / `super`; a
        // `mod x;` declaration is its own file.
        if item.content.is_some() {
            self.module.push(item.ident.to_string());
            syn::visit::visit_item_mod(self, item);
            self.module.pop();
        }
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.use_tree(&mut Vec::new(), &item.tree);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let segments = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let line = path
            .segments
            .first()
            .map_or(0, |s| s.ident.span().start().line);
        self.record(segments, line);
        syn::visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.tokens(mac.tokens.clone());
        syn::visit::visit_macro(self, mac);
    }
}

/// Every crate-relative path `file` names.
fn references(file: &Path, with_tests: bool) -> BTreeSet<Reference> {
    let text = std::fs::read_to_string(file).unwrap();
    let parsed = syn::parse_file(&text).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    let mut collector = Collector {
        module: module_of(file),
        with_tests,
        found: BTreeSet::new(),
    };
    collector.visit_file(&parsed);
    collector.found
}

fn files_of(modules: &[&str]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for module in modules {
        let file = src().join(format!("{module}.rs"));
        if file.is_file() {
            files.push(file);
        }
        let dir = src().join(module);
        if dir.is_dir() {
            rust_files(&dir, &mut files);
        }
    }
    files
}

#[test]
fn the_collector_resolves_every_way_of_naming_a_path() {
    let file = src().join("registry/__boundary_probe.rs");
    // Parsed from a string with the module of a registry file.
    let text = r#"
        use crate::{config, client::{self, VersionState as State}};
        use super::super::api::*;
        use haruki_sekai_api::client::SekaiClient;
        fn f() { let _ = crate::client::protocol::for_region(x); }
        fn g() -> super::service::Registry { todo!() }
        fn h() { assert!(matches!(crate::api::internal::X, _)); }
        mod inner { use super::super::sibling::Y; }
        #[cfg(test)]
        mod tests { use crate::client::Test; }
    "#;
    let parsed = syn::parse_file(text).unwrap();
    for with_tests in [true, false] {
        let mut collector = Collector {
            module: module_of(&file),
            with_tests,
            found: BTreeSet::new(),
        };
        collector.visit_file(&parsed);
        let paths: BTreeSet<String> = collector.found.iter().map(Reference::joined).collect();
        for expected in [
            "config",
            "client",
            "client::VersionState",
            "api::*",
            "client::SekaiClient",
            "client::protocol::for_region",
            "registry::service::Registry",
            "api::internal::X",
            "registry::sibling::Y",
        ] {
            assert!(paths.contains(expected), "{expected} in {paths:?}");
        }
        assert_eq!(paths.contains("client::Test"), with_tests);
    }
}

/// The registry's only items from `crate::updater`: the master syncer it pulls
/// each region with. Through it (and the publish pipeline it runs) the
/// registry depends on the client's version identity: the region's version
/// file and identity headers live in `client::version_state` (it resets a
/// served region's login gate), and the registry writes them through the
/// same `VersionState` the API node shares with its client. Moving that
/// type out of the client is a refactor of its own; until then this edge is
/// the only one allowed, and it is pinned whole.
const REGISTRY_UPDATER_ITEMS: [&str; 3] = [
    "updater::sync::BUNDLE_VERSION_ENTRY",
    "updater::sync::MasterSyncer",
    "updater::sync::build_syncers",
];

/// The files the syncer brings along (its module, the publish pipeline it
/// runs, and the modules those name), and the only client items they may use.
const SYNCER_FILES: [&str; 6] = [
    "updater/sync.rs",
    "updater/publish.rs",
    "updater/git.rs",
    "updater/prune.rs",
    "updater/compact.rs",
    "updater/master/notify.rs",
];
const VERSION_IDENTITY: [&str; 3] = [
    "client::VersionError",
    "client::VersionEvent",
    "client::VersionState",
];

#[test]
fn registry_and_ingest_do_not_import_the_api_or_the_client() {
    let files = files_of(&["registry", "ingest"]);
    assert!(files.len() > 5, "found only {files:?}");
    let mut offenders = Vec::new();
    let mut updater = BTreeSet::new();
    for file in &files {
        for reference in references(file, true) {
            if reference.starts_with(&["api"]) || reference.starts_with(&["client"]) {
                offenders.push(format!(
                    "{}:{}: {}",
                    file.display(),
                    reference.line,
                    reference.joined()
                ));
            }
            // An allowed item, or a path through it (`MasterSyncer::new`).
            if reference.starts_with(&["updater"]) {
                let allowed = REGISTRY_UPDATER_ITEMS.iter().any(|item| {
                    let item: Vec<&str> = item.split("::").collect();
                    reference.starts_with(&item)
                });
                if !allowed {
                    updater.insert(reference.joined());
                }
            }
        }
    }
    assert!(offenders.is_empty(), "{}", offenders.join("\n"));
    assert!(
        updater.is_empty(),
        "the registry and the ingest use more of the updater than the syncer: {updater:?}"
    );
}

// The one allowed edge from the registry to the client, explicitly: the
// syncer and what it runs use the version identity and nothing else of the
// client (tests excluded), and the updater modules they name are the ones
// listed (a new one must be checked and added on purpose).
#[test]
fn the_registrys_only_way_to_the_client_is_the_version_identity() {
    let listed: BTreeSet<Vec<String>> = SYNCER_FILES
        .iter()
        .map(|file| module_of(&src().join(file)))
        .collect();
    let mut client_items = BTreeSet::new();
    let mut offenders = Vec::new();
    for file in SYNCER_FILES {
        let path = src().join(file);
        for reference in references(&path, false) {
            if reference.starts_with(&["api"]) {
                offenders.push(format!("{file}:{}: {}", reference.line, reference.joined()));
            }
            if reference.starts_with(&["client"]) {
                client_items.insert(reference.path[..2.min(reference.path.len())].join("::"));
            }
            // An updater module it names must be one of the listed files
            // (an item of one: `updater::publish::X`, or `master::notify_sync_peers`,
            // re-exported from `master/notify.rs`).
            if reference.starts_with(&["updater"]) && reference.path.len() > 1 {
                let module = &reference.path[..2];
                let notify = reference.joined() == "updater::master::notify_sync_peers";
                if !notify && !listed.iter().any(|m| m.as_slice() == module) {
                    offenders.push(format!("{file}:{}: {}", reference.line, reference.joined()));
                }
            }
        }
    }
    assert!(offenders.is_empty(), "{}", offenders.join("\n"));
    let expected: BTreeSet<String> = VERSION_IDENTITY.map(String::from).into();
    assert_eq!(client_items, expected);
}

/// What differs between CP and Nuverse is a method of
/// `client::protocol::Protocol`; the service never branches on the family
/// itself (`ServerRegion::is_cp_server` stays for library users only).
#[test]
fn the_service_asks_the_protocol_instead_of_branching_on_the_family() {
    struct Calls(Vec<usize>);
    impl<'ast> Visit<'ast> for Calls {
        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if call.method == "is_cp_server" {
                self.0.push(call.method.span().start().line);
            }
            syn::visit::visit_expr_method_call(self, call);
        }
        fn visit_path(&mut self, path: &'ast syn::Path) {
            if let Some(last) = path.segments.last() {
                if last.ident == "is_cp_server" {
                    self.0.push(last.ident.span().start().line);
                }
            }
            syn::visit::visit_path(self, path);
        }
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            fn scan(tokens: TokenStream, out: &mut Vec<usize>) {
                for tree in tokens {
                    match tree {
                        TokenTree::Ident(ident) if ident == "is_cp_server" => {
                            out.push(ident.span().start().line)
                        }
                        TokenTree::Group(group) => scan(group.stream(), out),
                        _ => {}
                    }
                }
            }
            scan(mac.tokens.clone(), &mut self.0);
            syn::visit::visit_macro(self, mac);
        }
    }
    let mut files = Vec::new();
    rust_files(&src(), &mut files);
    assert!(files.len() > 20, "found only {files:?}");
    let mut offenders = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let parsed = syn::parse_file(&text).unwrap();
        let mut calls = Calls(Vec::new());
        calls.visit_file(&parsed);
        offenders.extend(
            calls
                .0
                .iter()
                .map(|line| format!("{}:{line}", file.display())),
        );
    }
    assert!(offenders.is_empty(), "{}", offenders.join("\n"));
}

/// The leaf crates under `crates/` never depend on the app, nor on each other
/// except through `sekai-core` (normal, dev, build and target-specific
/// dependencies, under any `package = ...` rename).
#[test]
fn workspace_crates_depend_only_on_sekai_core() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifests: Vec<PathBuf> = std::fs::read_dir(root.join("crates"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("Cargo.toml"))
        .filter(|path| path.is_file())
        .collect();
    assert!(manifests.len() >= 5, "found only {manifests:?}");
    let parse = |path: &Path| -> toml_edit::DocumentMut {
        std::fs::read_to_string(path).unwrap().parse().unwrap()
    };
    let package =
        |doc: &toml_edit::DocumentMut| doc["package"]["name"].as_str().unwrap().to_string();
    let mut workspace: BTreeSet<String> = manifests.iter().map(|m| package(&parse(m))).collect();
    workspace.insert(package(&parse(&root.join("Cargo.toml"))));
    assert!(workspace.contains("sekai-core") && workspace.contains("haruki-sekai-api"));

    let mut offenders = Vec::new();
    for manifest in &manifests {
        let doc = parse(manifest);
        let name = package(&doc);
        let mut tables: Vec<&dyn toml_edit::TableLike> = Vec::new();
        let sections = ["dependencies", "dev-dependencies", "build-dependencies"];
        for section in sections {
            if let Some(table) = doc.get(section).and_then(|t| t.as_table_like()) {
                tables.push(table);
            }
        }
        if let Some(targets) = doc.get("target").and_then(|t| t.as_table_like()) {
            for (_, target) in targets.iter() {
                for section in sections {
                    if let Some(table) = target.get(section).and_then(|t| t.as_table_like()) {
                        tables.push(table);
                    }
                }
            }
        }
        for table in tables {
            for (key, value) in table.iter() {
                let dependency = value
                    .as_table_like()
                    .and_then(|t| t.get("package"))
                    .and_then(|p| p.as_str())
                    .unwrap_or(key)
                    .to_string();
                let allowed = dependency == "sekai-core" && name != "sekai-core";
                if workspace.contains(&dependency) && !allowed {
                    offenders.push(format!("{name} -> {dependency}"));
                }
            }
        }
    }
    assert!(offenders.is_empty(), "{}", offenders.join("\n"));
}
