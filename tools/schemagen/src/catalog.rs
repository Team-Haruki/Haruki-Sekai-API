//! The table catalog: models + overrides -> tables, with every consistency
//! check the generator enforces before writing anything.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sekai_schema::naming;

use crate::models::Model;
use crate::overrides::Overrides;

/// One generated table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    /// Table name (`musicartists`).
    pub name: String,
    /// Ent schema type name (`MusicArtist`).
    pub schema_name: String,
    /// Model file stem that defines it.
    pub model_file: String,
    /// `(column, type)`, `server_region` last.
    pub columns: Vec<(String, String)>,
    /// Unique keys as `schema_info.json` lists them (the default key says
    /// `id`, meaning `game_id`; overrides use DB names).
    pub unique_keys: Vec<Vec<String>>,
    /// Non-unique indexes (Ent and DDL only).
    pub indexes: Vec<Vec<String>>,
    /// The real master file stem ingested into it.
    pub file_stem: String,
}

impl Table {
    /// Unique keys with DB column names (`id` -> `game_id`).
    pub fn unique_key_columns(&self) -> Vec<Vec<String>> {
        self.unique_keys
            .iter()
            .map(|key| {
                key.iter()
                    .map(|c| if c == "id" { "game_id" } else { c }.to_string())
                    .collect()
            })
            .collect()
    }

    fn has_column(&self, column: &str) -> bool {
        self.columns.iter().any(|(c, _)| c == column)
    }
}

/// Builds the tables, ordered by model file name (the order of
/// `schema_info.json`), or every problem found.
pub fn build(models: &[Model], overrides: &Overrides) -> Result<Vec<Table>, Vec<String>> {
    let mut problems = Vec::new();
    let aliases: BTreeSet<&str> = models.iter().map(|m| m.alias.as_str()).collect();
    for alias in overrides.table_names.keys() {
        if !aliases.contains(alias.as_str()) {
            problems.push(format!("table_names: no model has the alias {alias:?}"));
        }
    }

    // Table name per model, then collisions.
    let named: Vec<(&Model, String)> = models
        .iter()
        .map(|m| {
            let name = overrides
                .table_names
                .get(&m.alias)
                .cloned()
                .unwrap_or_else(|| naming::pluralize(&m.alias));
            (m, name)
        })
        .collect();
    let mut by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (model, name) in &named {
        by_name
            .entry(name.as_str())
            .or_default()
            .push(model.file_stem.as_str());
    }
    for (table, winner) in &overrides.collisions {
        match by_name.get(table.as_str()) {
            Some(files) if files.len() > 1 && files.contains(&winner.as_str()) => {}
            Some(files) if files.len() > 1 => problems.push(format!(
                "collisions: {table} is defined by {files:?}, not by {winner:?}"
            )),
            _ => problems.push(format!(
                "collisions: {table} is not produced by several model files (stale entry)"
            )),
        }
    }
    for (table, files) in &by_name {
        if files.len() > 1 && !overrides.collisions.contains_key(*table) {
            problems.push(format!(
                "table {table} is produced by several model files {files:?}: rename one \
                 (table_names) or choose one in collisions"
            ));
        }
    }

    let stems_by_table: HashMap<&str, Vec<&str>> =
        overrides
            .file_stems
            .iter()
            .fold(HashMap::new(), |mut acc, (stem, table)| {
                acc.entry(table.as_str()).or_default().push(stem.as_str());
                acc
            });

    let mut tables = Vec::new();
    for (model, name) in named {
        if let Some(winner) = overrides.collisions.get(&name) {
            if *winner != model.file_stem {
                continue;
            }
        }
        let table_override = overrides.tables.get(&name).cloned().unwrap_or_default();
        let unique_keys = table_override.unique_keys.unwrap_or_else(|| {
            if model.has_id {
                vec![vec!["id".to_string(), "server_region".to_string()]]
            } else {
                Vec::new()
            }
        });
        let file_stem = match stems_by_table.get(name.as_str()).map(Vec::as_slice) {
            Some([stem]) => stem.to_string(),
            Some(stems) => {
                problems.push(format!("file_stems: {name} has several stems {stems:?}"));
                String::new()
            }
            None => {
                problems.push(format!(
                    "file_stems: no master file stem maps to {name} (add `<fileStem>: {name}`)"
                ));
                String::new()
            }
        };
        tables.push(Table {
            name,
            schema_name: model.schema_name.clone(),
            model_file: model.file_stem.clone(),
            columns: model.columns.clone(),
            unique_keys,
            indexes: table_override.indexes,
            file_stem,
        });
    }

    check_tables(&tables, overrides, &mut problems);
    if problems.is_empty() {
        Ok(tables)
    } else {
        Err(problems)
    }
}

fn check_tables(tables: &[Table], overrides: &Overrides, problems: &mut Vec<String>) {
    let by_name: HashMap<&str, &Table> = tables.iter().map(|t| (t.name.as_str(), t)).collect();
    for name in overrides.tables.keys() {
        if !by_name.contains_key(name.as_str()) {
            problems.push(format!("tables: no table {name}"));
        }
    }
    for table in tables {
        for (column, _) in &table.columns {
            if !is_plain_identifier(column) {
                problems.push(format!(
                    "{}: column {column:?} is not a lowercase ASCII identifier of at most \
                     {MAX_IDENTIFIER} bytes",
                    table.name
                ));
            }
        }
        if !is_plain_identifier(&table.name) {
            problems.push(format!(
                "table name {:?} is not a lowercase ASCII identifier of at most \
                 {MAX_IDENTIFIER} bytes",
                table.name
            ));
        }
        for key in table.unique_key_columns() {
            for column in key.iter().filter(|c| !table.has_column(c)) {
                problems.push(format!(
                    "{}: unique key column {column} is not a column",
                    table.name
                ));
            }
        }
        for index in &table.indexes {
            for column in index.iter().filter(|c| *c != "id" && !table.has_column(c)) {
                problems.push(format!(
                    "{}: index column {column} is not a column",
                    table.name
                ));
            }
        }
    }

    // The ingest's lookup (MasterSchema): a key two tables register binds a
    // stem to whichever comes last.
    let mut lookup: HashMap<String, &str> = HashMap::new();
    for table in tables {
        for key in naming::table_lookup_keys(&table.name) {
            if let Some(previous) = lookup.insert(key.clone(), table.name.as_str()) {
                if previous != table.name {
                    problems.push(format!(
                        "tables {previous} and {} both register the stem key {key:?}: the \
                         ingest could not tell their files apart (rename one in table_names)",
                        table.name
                    ));
                }
            }
        }
    }
    for (stem, table) in &overrides.file_stems {
        if !by_name.contains_key(table.as_str()) {
            problems.push(format!(
                "file_stems: {stem} maps to {table}, which is not a table"
            ));
            continue;
        }
        let resolved = naming::resolve_stem(stem, |key| lookup.get(key).copied());
        if resolved != Some(table.as_str()) {
            problems.push(format!(
                "file_stems: the ingest resolves {stem} to {resolved:?}, not {table}"
            ));
        }
    }
}

/// PostgreSQL's identifier limit (NAMEDATALEN - 1): a longer name is cut
/// silently, so the database would hold another name than the schema.
const MAX_IDENTIFIER: usize = 63;

/// A lowercase ASCII identifier PostgreSQL keeps as it is. Keywords are
/// fine: every generated statement quotes its identifiers (the DDL, the
/// ingest's SQL, Ent), and a column's name is its JSON key's, which cannot be
/// renamed. Quoting is also why case matters: `"Name"` is not `name`.
fn is_plain_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= MAX_IDENTIFIER
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(file: &str, alias: &str, columns: &[&str], has_id: bool) -> Model {
        Model {
            file_stem: file.to_string(),
            alias: alias.to_string(),
            schema_name: alias.to_string(),
            columns: columns
                .iter()
                .map(|c| {
                    let (n, t) = c.split_once(':').unwrap();
                    (n.to_string(), t.to_string())
                })
                .chain([("server_region".to_string(), "string".to_string())])
                .collect(),
            has_id,
        }
    }

    fn overrides(yaml: &str) -> Overrides {
        Overrides::parse(yaml).unwrap()
    }

    #[test]
    fn builds_tables_with_default_and_overridden_keys() {
        let models = [
            model("cards", "card", &["game_id:int64"], true),
            model("ngwords", "ngword", &["word:string"], false),
            model("boxes", "box", &["game_id:int64", "kind:string"], true),
        ];
        let tables = build(
            &models,
            &overrides(
                "file_stems: {cards: cards, ngWords: ngwords, box: boxes}\n\
                 tables:\n  boxes: {unique_keys: [[kind, id, server_region]], indexes: [[server_region, id]]}\n",
            ),
        )
        .unwrap();
        assert_eq!(tables[0].name, "cards");
        assert_eq!(tables[0].unique_keys, [["id", "server_region"]]);
        assert!(tables[1].unique_keys.is_empty());
        assert_eq!(tables[2].name, "boxes");
        assert_eq!(
            tables[2].unique_key_columns(),
            [["kind", "game_id", "server_region"]]
        );
        assert_eq!(tables[2].file_stem, "box");
    }

    #[test]
    fn reports_every_inconsistency() {
        let models = [
            model("cards", "card", &["game_id:int64"], true),
            model("card_copies", "cards", &["game_id:int64"], true),
            model("levels", "level", &["level:int64"], false),
        ];
        let problems = build(
            &models,
            &overrides(
                "file_stems: {cards: cards, levelz: levels, other: nothing}\n\
                 table_names: {missing: x}\n\
                 tables:\n  levels: {unique_keys: [[nope, server_region]], indexes: [[gone]]}\n  ghost: {}\n",
            ),
        )
        .unwrap_err();
        let text = problems.join("\n");
        for expected in [
            "table_names: no model has the alias \"missing\"",
            "table cards is produced by several model files [\"cards\", \"card_copies\"]",
            "levels: unique key column nope is not a column",
            "levels: index column gone is not a column",
            "tables: no table ghost",
            "file_stems: other maps to nothing, which is not a table",
            "file_stems: the ingest resolves levelz to None, not levels",
        ] {
            assert!(text.contains(expected), "{expected}\n---\n{text}");
        }
    }

    #[test]
    fn a_collision_decision_keeps_one_model() {
        let models = [
            model("cards", "card", &["game_id:int64"], true),
            model(
                "card_copies",
                "cards",
                &["game_id:int64", "extra:string"],
                true,
            ),
        ];
        let tables = build(
            &models,
            &overrides("file_stems: {cards: cards}\ncollisions: {cards: card_copies}\n"),
        )
        .unwrap();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].model_file, "card_copies");
        let problems = build(
            &models[..1],
            &overrides("file_stems: {cards: cards}\ncollisions: {cards: cards}\n"),
        )
        .unwrap_err();
        assert!(problems[0].contains("stale entry"), "{problems:?}");
    }

    #[test]
    fn refuses_tables_the_ingest_could_not_tell_apart() {
        let models = [
            model("ab", "ab", &["game_id:int64"], true),
            model("abses", "abs", &["game_id:int64"], true),
        ];
        // Aliases `ab` and `abs` both pluralize to `abs`.
        let problems = build(&models, &overrides("file_stems: {ab: abs}\n")).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("several model files")));
        let models = [
            model("ab", "ab", &["game_id:int64"], true),
            model("c", "c", &["game_id:int64"], true),
        ];
        // Tables `abs` (keys abs, ab) and `cs` (keys cs, c): distinct.
        assert!(build(&models, &overrides("file_stems: {ab: abs, c: cs}\n")).is_ok());
        let models = [
            model("x", "x", &["game_id:int64"], true),
            model("xe", "xe", &["game_id:int64"], true),
        ];
        // `x` -> `xes` (keys xes, xe); `xe` renamed to `xe` (key xe): the
        // stem `xe` would reach either table.
        let problems = build(
            &models,
            &overrides("file_stems: {x: xes, xe: xe}\ntable_names: {xe: xe}\n"),
        )
        .unwrap_err();
        assert!(
            problems
                .iter()
                .any(|p| p.contains("both register the stem key \"xe\"")),
            "{problems:?}"
        );
    }

    #[test]
    fn keywords_are_names_but_case_and_length_are_checked() {
        for name in ["select", "order", "user", "window", "left", "level", "_x1"] {
            assert!(is_plain_identifier(name), "{name}");
        }
        let long = "a".repeat(MAX_IDENTIFIER + 1);
        for name in ["Name", "1st", "", "a-b", "a b", "\"q\"", long.as_str()] {
            assert!(!is_plain_identifier(name), "{name}");
        }
        assert!(is_plain_identifier(&"a".repeat(MAX_IDENTIFIER)));
        let models = [model(
            "picks",
            "pick",
            &["select:string", "Bad:int64"],
            false,
        )];
        let problems = build(&models, &overrides("file_stems: {picks: picks}\n")).unwrap_err();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("column \"Bad\""), "{problems:?}");
    }
}
