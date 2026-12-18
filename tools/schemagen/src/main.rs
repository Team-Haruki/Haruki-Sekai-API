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
    skipped: Vec<String>,
}

fn generate(root: &Path) -> Result<Generated, Vec<String>> {
    let (models, skipped) = models::read_models(&root.join(MODELS_DIR)).map_err(|e| vec![e])?;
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
        skipped,
    })
}

/// Ent files on disk that are not generated any more.
fn stale_ent_files(root: &Path, generated: &Generated) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root.join(ENT_DIR)) else {
        return Vec::new();
    };
    let mut stale: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|name| name.ends_with(".go"))
        .map(|name| format!("{ENT_DIR}/{name}"))
        .filter(|path| !generated.files.iter().any(|(p, _)| p == path))
        .collect();
    stale.sort();
    stale
}

/// Generated files whose content on disk differs (or is missing), and stale
/// Ent files.
fn differences(root: &Path, generated: &Generated) -> Vec<String> {
    let mut out: Vec<String> = generated
        .files
        .iter()
        .filter(|(path, content)| {
            std::fs::read_to_string(root.join(path)).ok().as_deref() != Some(content.as_str())
        })
        .map(|(path, _)| format!("differs: {path}"))
        .collect();
    out.extend(
        stale_ent_files(root, generated)
            .into_iter()
            .map(|p| format!("stale: {p}")),
    );
    out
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
    for path in stale_ent_files(root, generated) {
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
    for skipped in &generated.skipped {
        eprintln!("skipped: {skipped}");
    }
    if check {
        let differences = differences(&root, &generated);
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
        assert_eq!(differences(&repo(), &generated), Vec::<String>::new());
        assert!(generated.skipped.is_empty(), "{:?}", generated.skipped);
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
        let mut lookup = HashMap::new();
        for table in &tables {
            for key in sekai_schema::naming::table_lookup_keys(&table.name) {
                lookup.insert(key, table.name.clone());
            }
        }
        for model in &models {
            let resolved = sekai_schema::naming::resolve_stem(&model.alias, |k| {
                lookup.get(k).map(String::as_str)
            });
            assert_eq!(
                resolved,
                Some(sekai_schema::naming::pluralize(&model.alias).as_str()),
                "{}",
                model.alias
            );
        }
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
