//! Reads `src/models/*.rs`, the Rust "IDL" of the master tables: each file
//! declares `pub type Alias = Vec<RootElement>;` and the root struct. Parsed
//! with regexes (the files are not compiled into anything that could be
//! introspected), exactly as `tools/ent_generator` did.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use regex::Regex;

/// One model file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    /// File name without `.rs` (`music_artists`).
    pub file_stem: String,
    /// Lowercased type alias (`musicartist`): the singular of the table name.
    pub alias: String,
    /// Ent schema type name: the root struct without `Element` (`MusicArtist`).
    pub schema_name: String,
    /// `(column, type)` in declaration order, `server_region` last; `id` is
    /// `game_id`. Types are `schema_info.json`'s: `int64`, `float64`, `bool`,
    /// `string`, `json.RawMessage`.
    pub columns: Vec<(String, String)>,
    /// The JSON has an `id` (now `game_id`): the default unique key.
    pub has_id: bool,
}

/// Every model file of `dir`, by file name. A file without a root alias or
/// with an empty root struct is skipped and reported in the second list.
pub fn read_models(dir: &Path) -> Result<(Vec<Model>, Vec<String>), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("reading {}: {e}", dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|path| is_model_file(path))
        .collect();
    entries.sort();
    let mut models = Vec::new();
    let mut skipped = Vec::new();
    for path in entries {
        let content =
            fs::read_to_string(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        let file_stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        match parse_model(&file_stem, &content) {
            Ok(model) => models.push(model),
            Err(reason) => skipped.push(format!("{file_stem}.rs ({reason})")),
        }
    }
    Ok((models, skipped))
}

fn is_model_file(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()) == Some("rs")
        && path.file_stem().and_then(|stem| stem.to_str()) != Some("mod")
}

/// Parses one model file's source.
pub fn parse_model(file_stem: &str, content: &str) -> Result<Model, String> {
    let (alias, root_struct) =
        extract_root_type(content).ok_or_else(|| "no pub type alias found".to_string())?;
    let fields = extract_struct_fields(content, &root_struct);
    if fields.is_empty() {
        return Err(format!("struct {root_struct} has no fields"));
    }
    let simple_enums = extract_simple_enums(content);
    let (mut columns, has_id) = build_columns(&fields, &simple_enums);
    columns.push(("server_region".to_string(), "string".to_string()));
    Ok(Model {
        file_stem: file_stem.to_string(),
        alias,
        schema_name: derive_schema_name(&root_struct),
        columns,
        has_id,
    })
}

/// `pub type XXX = Vec<YYY>;` -> (lowercased `XXX`, `YYY`).
fn extract_root_type(file_content: &str) -> Option<(String, String)> {
    let re = Regex::new(r"pub\s+type\s+(\w+)\s*=\s*Vec\s*<\s*(\w+)\s*>\s*;").unwrap();
    let caps = re.captures(file_content)?;
    Some((caps[1].to_lowercase(), caps[2].to_string()))
}

/// The Ent schema name (PascalCase singular) from the root struct name.
fn derive_schema_name(root_struct: &str) -> String {
    root_struct
        .strip_suffix("Element")
        .unwrap_or(root_struct)
        .to_string()
}

/// `(field, type)` of `struct_name`'s `pub` fields, in order.
fn extract_struct_fields(file_content: &str, struct_name: &str) -> Vec<(String, String)> {
    let struct_re = Regex::new(&format!(r"pub struct {} \{{", regex::escape(struct_name))).unwrap();
    let Some(found) = struct_re.find(file_content) else {
        return Vec::new();
    };
    let start = found.end();
    // The matching closing brace.
    let mut depth = 1;
    let mut end = start;
    for (i, ch) in file_content[start..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = start + i;
                    break;
                }
            }
            _ => {}
        }
    }
    let struct_body = &file_content[start..end];

    // `pub field_name: Type,` declarations. rustfmt wraps a long one after the
    // colon (`pub name:\n    Option<Vec<T>>,`), so continuation lines are
    // joined until the declaration ends with a comma.
    let field_re = Regex::new(r"pub (\w+)\s*:\s*(.+?)\s*,?\s*$").unwrap();
    let mut fields = Vec::new();
    let mut pending: Option<String> = None;
    for line in struct_body.lines() {
        let trimmed = line.trim();
        let declaration = match pending.take() {
            Some(mut open) => {
                open.push(' ');
                open.push_str(trimmed);
                open
            }
            None if trimmed.starts_with("pub ") => trimmed.to_string(),
            None => continue,
        };
        if !declaration.ends_with(',') {
            pending = Some(declaration);
            continue;
        }
        push_field(&field_re, &declaration, &mut fields);
    }
    if let Some(declaration) = pending {
        push_field(&field_re, &declaration, &mut fields);
    }
    fields
}

fn push_field(field_re: &Regex, declaration: &str, fields: &mut Vec<(String, String)>) {
    if let Some(caps) = field_re.captures(declaration) {
        let typ = caps[2].trim().to_string();
        if !typ.is_empty() {
            fields.push((caps[1].to_string(), typ));
        }
    }
}

/// Names of the file's enums with unit variants only: serde writes them as
/// plain strings.
fn extract_simple_enums(file_content: &str) -> HashSet<String> {
    let enum_re = Regex::new(r"pub enum (\w+)\s*\{([^}]+)\}").unwrap();
    enum_re
        .captures_iter(file_content)
        .filter(|caps| {
            // No tuple variants `Variant(...)` or struct variants `Variant {...}`
            // (attributes, comments and blank lines aside).
            !caps[2].lines().any(|line| {
                let trimmed = line.trim();
                if trimmed.is_empty()
                    || trimmed.starts_with('#')
                    || trimmed.starts_with("//")
                    || trimmed.starts_with(']')
                {
                    return false;
                }
                trimmed.contains('(') || trimmed.contains('{')
            })
        })
        .map(|caps| caps[1].to_string())
        .collect()
}

/// The `schema_info.json` type of a Rust field type.
fn column_type(rust_type: &str, simple_enums: &HashSet<String>) -> &'static str {
    let inner = rust_type
        .strip_prefix("Option<")
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(rust_type);
    match inner {
        "i64" | "i32" | "u64" | "u32" => "int64",
        "f64" | "f32" => "float64",
        "bool" => "bool",
        "String" => "string",
        _ if simple_enums.contains(inner) => "string",
        _ => "json.RawMessage",
    }
}

/// camelCase -> snake_case (a field already in snake_case is unchanged).
fn to_snake_case(s: &str) -> String {
    let mut result = String::new();
    for (i, c) in s.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            result.push('_');
        }
        result.push(c.to_ascii_lowercase());
    }
    result
}

/// Columns of the fields (`id` -> `game_id`, the Ent primary key being `id`)
/// and whether there was an `id`.
fn build_columns(
    fields: &[(String, String)],
    simple_enums: &HashSet<String>,
) -> (Vec<(String, String)>, bool) {
    let mut has_id = false;
    let columns = fields
        .iter()
        .map(|(field_name, field_type)| {
            let mut column = to_snake_case(field_name);
            if column == "id" {
                has_id = true;
                column = "game_id".to_string();
            }
            (column, column_type(field_type, simple_enums).to_string())
        })
        .collect();
    (columns, has_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_fields_wrapped_by_rustfmt() {
        let source = r#"
pub struct SampleElement {
    pub card_rarity_type: Option<String>,

    pub world_bloom_support_deck_character_bonuses:
        Option<Vec<WorldBloomSupportDeckCharacterBonus>>,

    pub bonus_rate: Option<f64>,
    pub last: Option<i64>
}
"#;
        let fields = extract_struct_fields(source, "SampleElement");
        assert_eq!(
            fields,
            vec![
                ("card_rarity_type".to_string(), "Option<String>".to_string()),
                (
                    "world_bloom_support_deck_character_bonuses".to_string(),
                    "Option<Vec<WorldBloomSupportDeckCharacterBonus>>".to_string()
                ),
                ("bonus_rate".to_string(), "Option<f64>".to_string()),
                ("last".to_string(), "Option<i64>".to_string()),
            ]
        );
        let (columns, has_id) = build_columns(&fields, &HashSet::new());
        assert!(!has_id);
        assert_eq!(
            columns[1],
            (
                "world_bloom_support_deck_character_bonuses".to_string(),
                "json.RawMessage".to_string()
            )
        );
        assert_eq!(
            columns[2],
            ("bonus_rate".to_string(), "float64".to_string())
        );
    }

    #[test]
    fn parses_a_model_file() {
        let source = r#"
pub type MusicArtist = Vec<MusicArtistElement>;

pub struct MusicArtistElement {
    pub id: Option<i64>,
    pub musicArtistType: Option<ArtistType>,
    pub detail: Option<Detail>,
    pub enabled: bool,
}

pub enum ArtistType {
    #[serde(rename = "a")]
    A,
    B,
}

pub enum Detail {
    Text(String),
}
"#;
        let model = parse_model("music_artists", source).unwrap();
        assert_eq!(model.alias, "musicartist");
        assert_eq!(model.schema_name, "MusicArtist");
        assert!(model.has_id);
        let columns: Vec<String> = model
            .columns
            .iter()
            .map(|(c, t)| format!("{c}:{t}"))
            .collect();
        assert_eq!(
            columns,
            [
                "game_id:int64",
                "music_artist_type:string",
                "detail:json.RawMessage",
                "enabled:bool",
                "server_region:string"
            ]
        );
        assert!(parse_model("x", "pub struct X {}").is_err());
        assert!(parse_model(
            "x",
            "pub type X = Vec<XElement>;\npub struct XElement {\n}\n"
        )
        .is_err());
    }
}
