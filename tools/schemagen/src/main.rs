//! schemagen: the single schema source's generator. Reads the model files
//! (`src/models/*.rs`) and `tools/schemagen/overrides.yaml` and writes
//!
//! * `schema_info.json` (the ingest's table map),
//! * `ent_schemas/generated/<table>.go` (Haruki-Cloud's Ent schemas),
//! * `docs/migrations/master_tables.sql` (DDL for `create_tables: false`
//!   ingest targets).
//!
//! `schemagen` writes them (and removes Ent files of tables that no longer
//! exist); `schemagen --check` only compares and exits 1 on any difference.
//! `--root <dir>` names the repository (default: this tool's `../..`). See
//! `docs/schema.md`.

mod catalog;
mod emit;
mod models;
mod overrides;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

const MODELS_DIR: &str = "src/models";
const OVERRIDES: &str = "tools/schemagen/overrides.yaml";
const SCHEMA_INFO: &str = "schema_info.json";
const ENT_DIR: &str = "ent_schemas/generated";
const DDL: &str = "docs/migrations/master_tables.sql";

/// Every generated file: repository-relative path and content.
struct Generated {
    files: Vec<(String, String)>,
    tables: usize,
}

fn generate(root: &Path) -> Result<Generated, Vec<String>> {
    let (models, skipped) = models::read_models(&root.join(MODELS_DIR)).map_err(|e| vec![e])?;
    // A model file that defines no table would silently leave its table out
    // of every output: refuse it like any other inconsistency.
    if !skipped.is_empty() {
        return Err(skipped
            .into_iter()
            .map(|file| {
                format!("{MODELS_DIR}/{file}: not a model (every file there defines a table)")
            })
            .collect());
    }
    let overrides = overrides::Overrides::load(&root.join(OVERRIDES)).map_err(|e| vec![e])?;
    let tables = catalog::build(&models, &overrides)?;
    let mut files = vec![(SCHEMA_INFO.to_string(), emit::schema_info_json(&tables))];
    for table in &tables {
        files.push((
            format!("{ENT_DIR}/{}", emit::ent_file_name(table)),
            emit::ent_go_schema(table),
        ));
    }
    files.push((DDL.to_string(), emit::ddl(&tables)));
    Ok(Generated {
        files,
        tables: tables.len(),
    })
}

/// Ent files on disk that are not generated any more (none when the
/// directory does not exist yet). An unreadable directory or entry is an
/// error: a stale file it hides would stay in Haruki-Cloud's copy.
fn stale_ent_files(root: &Path, generated: &Generated) -> Result<Vec<String>, String> {
    let dir = root.join(ENT_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("reading {ENT_DIR}: {e}")),
    };
    let mut stale = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("reading {ENT_DIR}: {e}"))?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| format!("{ENT_DIR}: file name {name:?} is not UTF-8"))?;
        let path = format!("{ENT_DIR}/{name}");
        if name.ends_with(".go") && !generated.files.iter().any(|(p, _)| *p == path) {
            stale.push(path);
        }
    }
    stale.sort();
    Ok(stale)
}

/// Generated files whose content on disk differs (or is missing), and stale
/// Ent files.
fn differences(root: &Path, generated: &Generated) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = generated
        .files
        .iter()
        .filter(|(path, content)| {
            std::fs::read_to_string(root.join(path)).ok().as_deref() != Some(content.as_str())
        })
        .map(|(path, _)| format!("differs: {path}"))
        .collect();
    out.extend(
        stale_ent_files(root, generated)?
            .into_iter()
            .map(|p| format!("stale: {p}")),
    );
    Ok(out)
}

fn write(root: &Path, generated: &Generated) -> Result<usize, String> {
    let mut changed = 0;
    for (path, content) in &generated.files {
        let full = root.join(path);
        if std::fs::read_to_string(&full).ok().as_deref() == Some(content.as_str()) {
            continue;
        }
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating {}: {e}", parent.display()))?;
        }
        std::fs::write(&full, content).map_err(|e| format!("writing {path}: {e}"))?;
        println!("wrote {path}");
        changed += 1;
    }
    for path in stale_ent_files(root, generated)? {
        std::fs::remove_file(root.join(&path)).map_err(|e| format!("removing {path}: {e}"))?;
        println!("removed {path}");
        changed += 1;
    }
    Ok(changed)
}

fn default_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn main() -> ExitCode {
    let mut check = false;
    let mut root = default_root();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" => check = true,
            "--root" => match args.next() {
                Some(dir) => root = PathBuf::from(dir),
                None => {
                    eprintln!("--root needs a directory");
                    return ExitCode::from(2);
                }
            },
            _ => {
                eprintln!("usage: schemagen [--check] [--root <repository>]");
                return ExitCode::from(2);
            }
        }
    }
    let generated = match generate(&root) {
        Ok(generated) => generated,
        Err(problems) => {
            for problem in problems {
                eprintln!("error: {problem}");
            }
            return ExitCode::from(2);
        }
    };
    if check {
        let differences = match differences(&root, &generated) {
            Ok(differences) => differences,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        };
        if differences.is_empty() {
            println!(
                "{} tables: every generated file is up to date",
                generated.tables
            );
            return ExitCode::SUCCESS;
        }
        for difference in differences {
            eprintln!("{difference}");
        }
        eprintln!(
            "run `cargo run --manifest-path tools/schemagen/Cargo.toml` and commit the result"
        );
        return ExitCode::FAILURE;
    }
    match write(&root, &generated) {
        Ok(changed) => {
            println!("{} tables, {changed} files changed", generated.tables);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};

    fn repo() -> PathBuf {
        default_root()
    }

    /// The committed schema_info.json, Ent schemas and DDL are what the
    /// generator makes of the committed models and overrides.
    #[test]
    fn committed_outputs_are_up_to_date() {
        let generated = generate(&repo()).unwrap_or_else(|p| panic!("{p:#?}"));
        assert_eq!(differences(&repo(), &generated), Ok(Vec::new()));
    }

    /// A scratch repository: the given model files, overrides and Ent files.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str, models: &[(&str, &str)], overrides: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "schemagen-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join(MODELS_DIR)).unwrap();
            std::fs::create_dir_all(root.join("tools/schemagen")).unwrap();
            for (file, source) in models {
                std::fs::write(root.join(MODELS_DIR).join(file), source).unwrap();
            }
            std::fs::write(root.join(OVERRIDES), overrides).unwrap();
            Self(root)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const CARD_MODEL: &str = "pub type Card = Vec<CardElement>;\n\
                              pub struct CardElement {\n    pub id: Option<i64>,\n}\n";

    /// A model file that defines no table fails the run instead of leaving
    /// its table out with exit status 0.
    #[test]
    fn a_file_that_is_not_a_model_is_an_error() {
        let scratch = Scratch::new(
            "skipped",
            &[
                ("cards.rs", CARD_MODEL),
                ("helpers.rs", "pub struct Helper {}\n"),
            ],
            "file_stems: {cards: cards}\n",
        );
        let problems = generate(&scratch.0)
            .err()
            .expect("a skipped model must fail");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("src/models/helpers.rs (no pub type alias found): not a model"),
            "{problems:?}"
        );
    }

    /// Writing creates the outputs, removes stale Ent files, and an
    /// unreadable Ent directory is an error rather than "nothing stale".
    #[test]
    fn stale_ent_files_are_removed_and_scan_errors_reported() {
        let scratch = Scratch::new(
            "stale",
            &[("cards.rs", CARD_MODEL)],
            "file_stems: {cards: cards}\n",
        );
        let root = &scratch.0;
        let generated = generate(root).unwrap();
        // No Ent directory yet: nothing is stale, everything differs.
        let missing = differences(root, &generated).unwrap();
        assert_eq!(missing.len(), generated.files.len(), "{missing:?}");
        assert_eq!(write(root, &generated), Ok(generated.files.len()));
        std::fs::write(root.join(ENT_DIR).join("gone.go"), "package schema\n").unwrap();
        std::fs::write(root.join(ENT_DIR).join("notes.txt"), "kept").unwrap();
        assert_eq!(
            differences(root, &generated),
            Ok(vec![format!("stale: {ENT_DIR}/gone.go")])
        );
        assert_eq!(write(root, &generated), Ok(1));
        assert_eq!(differences(root, &generated), Ok(Vec::new()));
        assert!(root.join(ENT_DIR).join("notes.txt").exists());

        std::fs::remove_dir_all(root.join(ENT_DIR)).unwrap();
        std::fs::write(root.join(ENT_DIR), "not a directory").unwrap();
        let error = differences(root, &generated).unwrap_err();
        assert!(
            error.starts_with(&format!("reading {ENT_DIR}: ")),
            "{error}"
        );
        assert!(write(root, &generated).is_err());
    }

    /// `tools/ent_generator`'s plural rule (verbatim, as the oracle) names
    /// every current model's table as the shared rule does.
    #[test]
    fn shared_plural_rule_names_every_model_as_before() {
        fn ent_generator_pluralize(name: &str) -> String {
            if name.ends_with('s') {
                name.to_string()
            } else if ["ch", "sh", "ss", "x", "z"]
                .iter()
                .any(|suffix| name.ends_with(suffix))
            {
                format!("{}es", name)
            } else if name.ends_with('y')
                && !["ay", "ey", "oy", "uy"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
            {
                format!("{}ies", &name[..name.len() - 1])
            } else {
                format!("{}s", name)
            }
        }
        let (models, _) = models::read_models(&repo().join(MODELS_DIR)).unwrap();
        assert!(models.len() > 100);
        let mut words: Vec<String> = models.iter().map(|m| m.alias.clone()).collect();
        words.extend(
            [
                "box", "match", "wish", "buzz", "day", "key", "toy", "guy", "category", "pass", "y",
            ]
            .map(str::to_string),
        );
        for word in &words {
            assert_eq!(
                sekai_schema::naming::pluralize(word),
                ent_generator_pluralize(word),
                "{word}"
            );
        }
        // And the ingest reaches each table from its model's alias.
        let overrides = overrides::Overrides::load(&repo().join(OVERRIDES)).unwrap();
        let tables = catalog::build(&models, &overrides).unwrap();
        assert_eq!(
            alias_resolution_problems(&models, &overrides, &tables),
            Vec::<String>::new()
        );
    }

    /// Tables the ingest does not reach from their model's alias. A table
    /// renamed in `table_names` is reached through its `file_stems` entry
    /// (checked by the catalog), not its alias, so it is left out.
    fn alias_resolution_problems(
        models: &[models::Model],
        overrides: &overrides::Overrides,
        tables: &[catalog::Table],
    ) -> Vec<String> {
        let mut lookup = HashMap::new();
        for table in tables {
            for key in sekai_schema::naming::table_lookup_keys(&table.name) {
                lookup.insert(key, table.name.clone());
            }
        }
        let mut problems = Vec::new();
        for table in tables {
            let model = models
                .iter()
                .find(|m| m.file_stem == table.model_file)
                .expect("every table comes from a model");
            if overrides.table_names.contains_key(&model.alias) {
                continue;
            }
            let resolved = sekai_schema::naming::resolve_stem(&model.alias, |k| {
                lookup.get(k).map(String::as_str)
            });
            if resolved != Some(table.name.as_str()) {
                problems.push(format!("{} resolves to {resolved:?}", model.alias));
            }
        }
        problems
    }

    /// A `table_names` override does not break the alias check, which still
    /// covers every other table.
    #[test]
    fn alias_resolution_skips_renamed_tables() {
        let models = [
            models::parse_model("cards", CARD_MODEL).unwrap(),
            models::parse_model(
                "foos",
                "pub type Foo = Vec<FooElement>;\npub struct FooElement {\n    pub id: Option<i64>,\n}\n",
            )
            .unwrap(),
        ];
        let overrides = overrides::Overrides::parse(
            "file_stems: {cards: cards, bars: bars}\ntable_names: {foo: bars}\n",
        )
        .unwrap();
        let tables = catalog::build(&models, &overrides).unwrap();
        assert_eq!(tables[1].name, "bars");
        assert_eq!(
            alias_resolution_problems(&models, &overrides, &tables),
            Vec::<String>::new()
        );
        // Without the skip the renamed table would be reported; a table the
        // ingest really cannot reach from its alias still is.
        let mut renamed = tables.clone();
        renamed[0].name = "decks".to_string();
        assert_eq!(
            alias_resolution_problems(&models, &overrides, &renamed),
            ["card resolves to None"]
        );
    }

    /// The explicit file stems are the real ones (registry manifests, the
    /// ingest's test fixture), each found in some region.
    #[test]
    fn file_stems_are_real_master_files() {
        #[derive(serde::Deserialize)]
        struct Fixture {
            files: BTreeMap<String, String>,
        }
        let fixture: Fixture = serde_json::from_str(
            &std::fs::read_to_string(repo().join("src/testdata/master_file_stems.json")).unwrap(),
        )
        .unwrap();
        let overrides = overrides::Overrides::load(&repo().join(OVERRIDES)).unwrap();
        for stem in overrides.file_stems.keys() {
            assert!(
                fixture.files.contains_key(stem),
                "{stem} is not a real master file"
            );
        }
    }

    /// Statements of the hand-written migrations in docs/migrations: every
    /// table, column, type and unique index they create is what the
    /// generated DDL creates (they are its history).
    #[test]
    fn hand_written_migrations_agree_with_the_generated_ddl() {
        let (models, _) = models::read_models(&repo().join(MODELS_DIR)).unwrap();
        let overrides = overrides::Overrides::load(&repo().join(OVERRIDES)).unwrap();
        let tables = catalog::build(&models, &overrides).unwrap();
        let columns: HashMap<(&str, &str), &'static str> = tables
            .iter()
            .flat_map(|t| {
                t.columns
                    .iter()
                    .map(move |(c, ty)| ((t.name.as_str(), c.as_str()), emit::pg_type(ty)))
            })
            .collect();
        let indexes: HashMap<String, (String, String)> = emit::indexes(&tables)
            .into_iter()
            .map(|i| (i.name.clone(), (i.table, i.columns.join(", "))))
            .collect();
        let create =
            regex::Regex::new(r"(?s)CREATE TABLE IF NOT EXISTS (\w+) \((.*?)\n\);").unwrap();
        let alter =
            regex::Regex::new(r"ALTER TABLE (\w+) ADD COLUMN IF NOT EXISTS (\w+) ([a-z ]+);")
                .unwrap();
        let index =
            regex::Regex::new(r"CREATE UNIQUE INDEX IF NOT EXISTS (\w+)\s+ON (\w+) \(([\w, ]+)\);")
                .unwrap();
        let mut checked = 0;
        let dir = repo().join("docs/migrations");
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name() != Some(std::ffi::OsStr::new("master_tables.sql")))
            .collect();
        files.sort();
        for file in files {
            let sql = std::fs::read_to_string(&file).unwrap();
            for caps in create.captures_iter(&sql) {
                let table = &caps[1];
                let mut previous = None;
                for line in caps[2].lines().map(str::trim).filter(|l| !l.is_empty()) {
                    let line = line.trim_end_matches(',');
                    if line.starts_with("id bigint GENERATED BY DEFAULT AS IDENTITY") {
                        continue;
                    }
                    let (column, ty) = line.split_once(' ').unwrap();
                    let ty = ty.trim_end_matches(" NOT NULL");
                    assert_eq!(
                        columns.get(&(table, column)),
                        Some(&ty),
                        "{file:?} {table}.{column}"
                    );
                    // Same column order as the model (Ent creates them so).
                    let position = tables
                        .iter()
                        .find(|t| t.name == table)
                        .and_then(|t| t.columns.iter().position(|(c, _)| c == column));
                    assert!(position > previous, "{file:?} {table}.{column} order");
                    previous = position;
                    checked += 1;
                }
            }
            for caps in alter.captures_iter(&sql) {
                assert_eq!(
                    columns.get(&(&caps[1], &caps[2])),
                    Some(&&caps[3]),
                    "{file:?} {}",
                    &caps[0]
                );
                checked += 1;
            }
            for caps in index.captures_iter(&sql) {
                assert_eq!(
                    indexes.get(&caps[1]),
                    Some(&(caps[2].to_string(), caps[3].to_string())),
                    "{file:?} {}",
                    &caps[0]
                );
                checked += 1;
            }
        }
        assert!(checked > 100, "only {checked} statements checked");
    }
}
