//! `tools/schemagen/overrides.yaml`: every decision the model files cannot
//! express (see the file's header and `docs/schema.md`).

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Overrides {
    /// Real master file stem -> table it is ingested into. Every table has
    /// exactly one; the generator checks the ingest's resolver agrees.
    #[serde(default)]
    pub file_stems: BTreeMap<String, String>,
    /// Model alias (lowercased type alias) -> table name, where the plural
    /// rule (`sekai_schema::naming::pluralize`) does not give the wanted one.
    #[serde(default)]
    pub table_names: BTreeMap<String, String>,
    /// Table -> the model file (stem, `music_artists`) that defines it, when
    /// several model files produce the same table name.
    #[serde(default)]
    pub collisions: BTreeMap<String, String>,
    /// Per-table keys and indexes, by table name.
    #[serde(default)]
    pub tables: BTreeMap<String, TableOverride>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableOverride {
    /// Replaces the default unique key (`[[id, server_region]]` when the
    /// model has an `id`, else none). DB column names; `[]` declares none.
    pub unique_keys: Option<Vec<Vec<String>>>,
    /// Non-unique indexes Haruki-Cloud needs (Ent and DDL only, never
    /// `schema_info.json`). `id` is the Ent primary key here, not the game id.
    #[serde(default)]
    pub indexes: Vec<Vec<String>>,
}

impl Overrides {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        Self::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        serde_yaml::from_str(text).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_section_and_rejects_unknown_keys() {
        let overrides = Overrides::parse(
            "file_stems: {ngWords: ngwords}\n\
             table_names: {cardraritie: cardrarities}\n\
             collisions: {cards: cards}\n\
             tables:\n  ngwords: {unique_keys: []}\n  musicdifficulties:\n    indexes: [[server_region, music_id]]\n",
        )
        .unwrap();
        assert_eq!(overrides.file_stems["ngWords"], "ngwords");
        assert_eq!(overrides.tables["ngwords"].unique_keys, Some(vec![]));
        assert!(overrides.tables["musicdifficulties"].unique_keys.is_none());
        assert_eq!(
            overrides.tables["musicdifficulties"].indexes,
            [["server_region", "music_id"]]
        );
        assert!(Overrides::parse("tables: {x: {unique_key: []}}").is_err());
        assert!(Overrides::parse("file_stem: {}").is_err());
    }
}
