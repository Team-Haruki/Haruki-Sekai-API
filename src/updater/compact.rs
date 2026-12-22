//! Lossless, row-streamed download variants of the largest JP and EN catalogs
//! (docs/compact-catalog-exports.md).

use std::collections::{HashMap, HashSet};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use anyhow::{bail, ensure};
use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value};

use crate::config::ServerRegion;
use crate::error::AppError;

/// Column name to dictionary: a cell of that column is an index into it.
const ENUM_KEY: &str = "__ENUM__";
/// The columns (`{column: true}`) some row has no key for: their null cells
/// are absent keys. An object like `__ENUM__`, so a reader that only knows
/// the Nuverse convention never takes it for a column.
const OPTIONAL_KEY: &str = "__OPTIONAL__";

/// Bound of the whole-table writer's columns and dictionaries. JP
/// `costume3ds` (58.6 MB, 130k rows) needs about 35 MB.
const MAX_TABLE_BYTES: usize = 64 * 1024 * 1024;

/// How a download variant is made from its source table.
#[derive(Debug, Clone, Copy)]
enum Shape {
    /// The rows stay; this field of each, an array of like objects, becomes
    /// columns.
    Field(&'static str),
    /// The whole table becomes columns.
    Table,
}

/// Source table, download variant and how it is made.
const EXPORTS: [(&str, &str, Shape); 3] = [
    ("cards", "compactCards", Shape::Field("cardParameters")),
    ("gachas", "compactGachas", Shape::Field("gachaDetails")),
    ("costume3ds", "compactCostume3ds", Shape::Table),
];

/// Whether the region's syncer writes the exports: JP and EN. TW, KR and CN
/// ship these catalogs small already, and `compact*` is the game's own
/// namespace there.
pub(super) fn exported_for(region: ServerRegion) -> bool {
    matches!(region, ServerRegion::Jp | ServerRegion::En)
}

/// Backfill missing exports and rebuild those older than their source. The
/// syncer preserves source mtimes on byte-identical updates. On a new bundle,
/// only export sources actually present in that bundle, and include the
/// derived names in its produced set before pruning. A bundle that ships a
/// target name itself wins: that file stays as it came.
pub(super) fn ensure_exports(
    region: ServerRegion,
    master_dir: &Path,
    sources: Option<&HashSet<String>>,
) -> Result<(bool, HashSet<String>), AppError> {
    let mut changed = false;
    let mut produced = HashSet::new();
    for (source, target, shape) in EXPORTS {
        let source_name = format!("{source}.json");
        if sources.is_some_and(|names| !names.contains(&source_name)) {
            continue;
        }
        let source_path = master_dir.join(source_name);
        let source_meta = match std::fs::metadata(&source_path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let target_name = format!("{target}.json");
        let target_path = master_dir.join(&target_name);
        let fresh = match std::fs::metadata(&target_path) {
            Ok(meta) => meta.len() > 0 && meta.modified()? >= source_meta.modified()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        if sources.is_some_and(|names| names.contains(&target_name)) {
            if !fresh {
                // Unpacked before its source: without this, the next poll
                // would take it for an outdated export and replace it.
                std::fs::File::options()
                    .write(true)
                    .open(&target_path)?
                    .set_modified(source_meta.modified()?)?;
            }
            continue;
        }
        if !fresh {
            if let Err(error) = write_export(&source_path, &target_path, shape) {
                tracing::warn!(
                    "{} Compact export {target_name} failed; dropping it: {error}",
                    region.as_str().to_uppercase()
                );
                // These downloads are optional. Continue publishing the
                // original, but never advertise an export of an older source.
                match std::fs::remove_file(&target_path) {
                    Ok(()) => changed = true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                continue;
            }
            changed = true;
        }
        produced.insert(target_name);
    }
    Ok((changed, produced))
}

fn write_export(source: &Path, target: &Path, shape: Shape) -> Result<(), AppError> {
    let tmp = target.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<(), AppError> {
        let reader = BufReader::with_capacity(256 * 1024, std::fs::File::open(source)?);
        let mut writer = BufWriter::with_capacity(256 * 1024, std::fs::File::create(&tmp)?);
        match shape {
            Shape::Field(field) => write_rows(reader, &mut writer, field),
            Shape::Table => write_table(reader, &mut writer, MAX_TABLE_BYTES),
        }
        .map_err(|e| AppError::ParseError(format!("compact master export: {e}")))?;
        writer.flush()?;
        drop(writer);
        std::fs::rename(&tmp, target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Copy the rows, with `field` of each turned into columns where possible.
fn write_rows(reader: impl Read, writer: &mut impl Write, field: &str) -> anyhow::Result<()> {
    writer.write_all(b"[")?;
    let mut first = true;
    crate::ingest_engine::stream_rows(reader, 1, |rows| {
        for mut row in rows {
            if let Some(value) = row.get_mut(field) {
                if let Some(compact) = compact_columns(value) {
                    *value = compact;
                }
            }
            if !first {
                writer.write_all(b",")?;
            }
            first = false;
            serde_json::to_writer(&mut *writer, &row)?;
        }
        Ok(())
    })?;
    writer.write_all(b"]")?;
    Ok(())
}

/// Use the Nuverse column + `__ENUM__` convention, retaining every field and
/// value. Heterogeneous rows stay as rows: missing keys must not become nulls.
fn compact_columns(value: &Value) -> Option<Value> {
    let rows = value.as_array().filter(|rows| !rows.is_empty())?;
    let first = rows.first()?.as_object()?;
    if first.is_empty() || first.contains_key("__ENUM__") {
        return None;
    }
    if !rows.iter().all(|row| {
        row.as_object().is_some_and(|row| {
            row.len() == first.len() && first.keys().all(|key| row.contains_key(key))
        })
    }) {
        return None;
    }
    let mut columns = Map::new();
    let mut enums = Map::new();
    for key in first.keys() {
        let values = rows.iter().map(|row| row[key].clone()).collect::<Vec<_>>();
        let mut lookup = HashMap::new();
        let mut dictionary = Vec::new();
        let mut indices = Vec::with_capacity(values.len());
        for value in &values {
            let encoded = serde_json::to_string(value).ok()?;
            let index = *lookup.entry(encoded).or_insert_with(|| {
                dictionary.push(value.clone());
                dictionary.len() - 1
            });
            indices.push(Value::from(index));
        }
        // Include the enum key and envelope overhead; don't enlarge unique
        // columns such as IDs. Dictionary order is first occurrence order.
        let plain_len = serde_json::to_vec(&values).ok()?.len();
        let indexed_len = serde_json::to_vec(&indices).ok()?.len()
            + serde_json::to_vec(&dictionary).ok()?.len()
            + serde_json::to_vec(key).ok()?.len()
            + 16;
        if indexed_len < plain_len {
            columns.insert(key.clone(), Value::Array(indices));
            enums.insert(key.clone(), Value::Array(dictionary));
        } else {
            columns.insert(key.clone(), Value::Array(values));
        }
    }
    // An empty dictionary is also a marker, distinguishing this encoding
    // from a future native object-shaped field in the unmodified source.
    columns.insert("__ENUM__".to_string(), Value::Object(enums));
    let compact = Value::Object(columns);
    (serde_json::to_vec(&compact).ok()?.len() < serde_json::to_vec(value).ok()?.len())
        .then_some(compact)
}

/// Write a flat table as one object of columns: `__ENUM__`, `__OPTIONAL__`
/// when a column needs it, then the columns by first appearance. The rows are
/// read once; what is held is each column's distinct values and one index per
/// cell, at most about `max_bytes`. Fails, instead of losing anything, on a
/// table columns cannot stand for.
fn write_table(reader: impl Read, writer: &mut impl Write, max_bytes: usize) -> anyhow::Result<()> {
    let mut columns: IndexMap<String, Column> = IndexMap::new();
    let mut row_count = 0usize;
    let mut text = Vec::new();
    crate::ingest_engine::stream_rows(reader, 1, |rows| {
        for row in rows {
            let Value::Object(row) = row else {
                bail!("row {row_count} is not an object");
            };
            for (key, value) in &row {
                ensure!(
                    key != ENUM_KEY && key != OPTIONAL_KEY,
                    "row {row_count} has the reserved key {key}"
                );
                if !columns.contains_key(key) {
                    // Before filling it up: one row can bring many columns.
                    let cells = (columns.len() + 1).saturating_mul(row_count);
                    check_bytes(cells.saturating_mul(CELL_BYTES), max_bytes)?;
                    let mut column = Column::default();
                    (0..row_count).for_each(|_| column.push_absent());
                    columns.insert(key.clone(), column);
                }
                text.clear();
                serde_json::to_writer(&mut text, value)?;
                columns[key].push(std::str::from_utf8(&text)?)?;
            }
            row_count += 1;
            for column in columns.values_mut() {
                if column.cells.len() < row_count {
                    column.push_absent();
                }
            }
            check_bytes(columns.values().map(Column::bytes).sum(), max_bytes)?;
        }
        Ok(())
    })?;
    // Without a column nothing would record how many rows there are.
    ensure!(!columns.is_empty(), "the table has no rows or no columns");

    write!(writer, "{{\"{ENUM_KEY}\":{{")?;
    let dictionaries = columns
        .iter()
        .filter(|(key, column)| column.is_dictionary(key));
    for (index, (key, column)) in dictionaries.enumerate() {
        if index > 0 {
            writer.write_all(b",")?;
        }
        serde_json::to_writer(&mut *writer, key)?;
        writer.write_all(b":")?;
        column.write_values(writer)?;
    }
    writer.write_all(b"}")?;
    let optional = columns
        .iter()
        .filter(|(_, column)| column.absent > 0)
        .map(|(key, _)| (key.clone(), Value::Bool(true)))
        .collect::<Map<_, _>>();
    if !optional.is_empty() {
        write!(writer, ",\"{OPTIONAL_KEY}\":")?;
        serde_json::to_writer(&mut *writer, &optional)?;
    }
    for (key, column) in &columns {
        writer.write_all(b",")?;
        serde_json::to_writer(&mut *writer, key)?;
        writer.write_all(b":")?;
        column.write_cells(writer, column.is_dictionary(key))?;
    }
    writer.write_all(b"}")?;
    Ok(())
}

fn check_bytes(bytes: usize, max_bytes: usize) -> anyhow::Result<()> {
    ensure!(
        bytes <= max_bytes,
        "its columns take {bytes} bytes, more than {max_bytes}"
    );
    Ok(())
}

/// The cell of a row that has no such key.
const ABSENT: u32 = u32::MAX;
const CELL_BYTES: usize = std::mem::size_of::<u32>();

/// One column of a table: per row an index into the distinct values (as JSON
/// text, in order of first appearance) or [`ABSENT`].
#[derive(Default)]
struct Column {
    cells: Vec<u32>,
    values: IndexSet<Box<str>>,
    /// Bytes of the values' text.
    text_len: usize,
    absent: usize,
    /// Encoded length of the cells as values, and as indices.
    plain_len: usize,
    indexed_len: usize,
}

impl Column {
    fn push_absent(&mut self) {
        self.cells.push(ABSENT);
        self.absent += 1;
        self.plain_len += "null,".len();
        self.indexed_len += "null,".len();
    }

    fn push(&mut self, text: &str) -> anyhow::Result<()> {
        let index = match self.values.get_index_of(text) {
            Some(index) => index,
            None => {
                self.text_len += text.len();
                self.values.insert_full(text.into()).0
            }
        };
        let index = u32::try_from(index)?;
        ensure!(index != ABSENT, "too many distinct values");
        self.cells.push(index);
        self.plain_len += text.len() + 1;
        self.indexed_len += index.checked_ilog10().unwrap_or(0) as usize + 2;
        Ok(())
    }

    /// Whether the cells are written as indices into the values: when that is
    /// smaller, key and envelope of the dictionary included, or when the
    /// column has absent keys next to nulls. A null cell is an absent key
    /// there, so the null has to be a dictionary entry.
    fn is_dictionary(&self, key: &str) -> bool {
        let dictionary_len = self.text_len + self.values.len() + key.len() + 16;
        self.indexed_len + dictionary_len < self.plain_len
            || (self.absent > 0 && self.values.contains("null"))
    }

    /// The dictionary (never empty: a column starts with a value).
    fn write_values(&self, writer: &mut impl Write) -> std::io::Result<()> {
        for (index, value) in self.values.iter().enumerate() {
            writer.write_all(if index == 0 { b"[" } else { b"," })?;
            writer.write_all(value.as_bytes())?;
        }
        writer.write_all(b"]")
    }

    fn write_cells(&self, writer: &mut impl Write, dictionary: bool) -> std::io::Result<()> {
        for (index, cell) in self.cells.iter().enumerate() {
            writer.write_all(if index == 0 { b"[" } else { b"," })?;
            match *cell {
                ABSENT => writer.write_all(b"null")?,
                cell if dictionary => write!(writer, "{cell}")?,
                cell => writer.write_all(self.values[cell as usize].as_bytes())?,
            }
        }
        writer.write_all(b"]")
    }

    /// Memory footprint: the cells, and per value its text, set entry (hash
    /// and pointer), index slot and allocation rounding.
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.cells.capacity() * CELL_BYTES
            + self.values.capacity() * 48
            + self.text_len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::nuverse_schema::NuverseSchemaStore;
    use serde_json::json;

    fn restore(value: Value) -> Value {
        let store =
            NuverseSchemaStore::from_slice(br#"{"master":{},"api":[],"schemas":[]}"#).unwrap();
        store
            .restore_master_table("compactRows".into(), value)
            .unwrap()
            .pop()
            .unwrap()
            .1
    }

    #[test]
    fn round_trip_columns_and_enums_without_losing_values() {
        let rows = Value::Array(
            (0..80)
                .map(|id| {
                    json!({
                        "id": id, "cardId": 12345, "type": "param1", "power": id * 2,
                        "null": null, "wish": false, "nested": {"x": [null, 2]},
                    })
                })
                .collect(),
        );
        let compact = compact_columns(&rows).unwrap();
        assert!(compact["__ENUM__"]["type"].is_array());
        assert_eq!(restore(compact.clone()), rows);
        assert_eq!(compact_columns(&rows).unwrap(), compact);
    }

    #[test]
    fn preserves_shapes_that_cannot_be_compacted_losslessly() {
        for value in [
            json!([]),
            json!({"param1": [1]}),
            json!([1, 2]),
            json!([{}, {}]),
            json!([{"x": 1}, {"y": 2}]),
            json!([{"x": null}, {}]),
            json!([{"__ENUM__": 1}]),
            json!([{"x": 1}]),
        ] {
            assert!(compact_columns(&value).is_none(), "{value}");
        }
    }

    #[test]
    fn backfill_is_atomic_idempotent_and_tracks_bundle_sources() {
        let dir = std::env::temp_dir().join(format!("haruki_compact_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("cards.json");
        let target = dir.join("compactCards.json");
        let params = (0..60)
            .map(|id| json!({"id": id, "power": id, "cardId": 1}))
            .collect::<Vec<_>>();
        let original = json!([{"id": 1, "cardParameters": params, "extra": [null, {"a": 2}]}]);
        std::fs::write(&source, serde_json::to_vec_pretty(&original).unwrap()).unwrap();
        let (changed, names) = ensure_exports(ServerRegion::Jp, &dir, None).unwrap();
        assert!(changed);
        assert_eq!(names, HashSet::from(["compactCards.json".into()]));
        let bytes = std::fs::read(&target).unwrap();
        let mut compact: Value = serde_json::from_slice(&bytes).unwrap();
        compact[0]["cardParameters"] = restore(compact[0]["cardParameters"].take());
        assert_eq!(compact, original);
        let modified = std::fs::metadata(&target).unwrap().modified().unwrap();
        assert!(!ensure_exports(ServerRegion::Jp, &dir, None).unwrap().0);
        assert_eq!(
            std::fs::metadata(&target).unwrap().modified().unwrap(),
            modified
        );
        assert!(
            ensure_exports(ServerRegion::Jp, &dir, Some(&HashSet::new()))
                .unwrap()
                .1
                .is_empty()
        );
        std::fs::write(&source, b"[{\"cardParameters\": []}, broken]").unwrap();
        assert!(write_export(&source, &target, Shape::Field("cardParameters")).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        // Force a stale export regardless of the filesystem clock granularity.
        let file = std::fs::File::open(&target).unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        let (changed, produced) = ensure_exports(ServerRegion::Jp, &dir, None).unwrap();
        assert!(changed);
        assert!(produced.is_empty());
        assert!(!target.exists());
        // A failed first export is also optional, and retries on later polls.
        assert_eq!(
            ensure_exports(ServerRegion::Jp, &dir, None).unwrap(),
            (false, HashSet::new())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Decode a whole-table export by the documented rules, strictly.
    fn restore_table(table: &Value) -> Vec<Value> {
        let table = table.as_object().unwrap();
        let enums = table[ENUM_KEY].as_object().unwrap();
        let optional = table.get(OPTIONAL_KEY).map(|names| {
            let names = names.as_object().unwrap();
            assert!(!names.is_empty() && names.values().all(|value| *value == json!(true)));
            names
        });
        let columns = table
            .iter()
            .filter(|(key, _)| *key != ENUM_KEY && *key != OPTIONAL_KEY)
            .map(|(key, cells)| (key, cells.as_array().unwrap()))
            .collect::<Vec<_>>();
        assert!(enums.keys().all(|key| table.contains_key(key)));
        let mut rows = vec![Map::new(); columns[0].1.len()];
        for (key, cells) in columns {
            assert_eq!(cells.len(), rows.len(), "{key}");
            let is_optional = optional.is_some_and(|names| names.contains_key(key));
            for (row, cell) in rows.iter_mut().zip(cells) {
                if cell.is_null() && is_optional {
                    continue;
                }
                let value = match enums.get(key) {
                    Some(values) if !cell.is_null() => &values[cell.as_u64().unwrap() as usize],
                    _ => cell,
                };
                row.insert(key.clone(), value.clone());
            }
        }
        rows.into_iter().map(Value::Object).collect()
    }

    fn table_of(source: &[u8], max_bytes: usize) -> anyhow::Result<String> {
        let mut out = Vec::new();
        write_table(source, &mut out, max_bytes)?;
        Ok(String::from_utf8(out)?)
    }

    fn round_trip(rows: &Value) -> Value {
        let source = serde_json::to_vec_pretty(rows).unwrap();
        let written = table_of(&source, MAX_TABLE_BYTES).unwrap();
        let table: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(Value::Array(restore_table(&table)), *rows, "{written}");
        // Compact JSON without repeated keys, and the same bytes every time.
        assert_eq!(serde_json::to_string(&table).unwrap(), written);
        assert_eq!(table_of(&source, MAX_TABLE_BYTES).unwrap(), written);
        table
    }

    fn set_outdated(path: &Path) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
    }

    #[test]
    fn documented_table_example_is_what_is_written() {
        let docs = include_str!("../../docs/compact-catalog-exports.md");
        let blocks = docs
            .split_once("checked by updater::compact::tests")
            .unwrap()
            .1
            .split("```json\n")
            .skip(1)
            .map(|block| block.split_once("\n```").unwrap().0)
            .collect::<Vec<_>>();
        let [rows, table] = blocks[..] else {
            panic!("expected two examples, found {}", blocks.len());
        };
        assert_eq!(table_of(rows.as_bytes(), MAX_TABLE_BYTES).unwrap(), table);
        round_trip(&serde_json::from_str(rows).unwrap());
    }

    #[test]
    fn table_tells_absent_keys_from_nulls() {
        let rows = (0..40)
            .map(|id| {
                let mut row = json!({"id": id, "kind": "default", "nullable": null});
                if id % 2 == 0 {
                    row["nullable"] = json!("some text");
                }
                // Absent in the first rows.
                if id > 5 {
                    row["late"] = json!(id * 1000);
                }
                // Absent, null and a value. A dictionary saves nothing here:
                // the null next to absent keys is what asks for it.
                if id == 7 || id == 8 {
                    row["both"] = [Value::Null, json!(1)][id % 2].clone();
                }
                if id == 3 {
                    row["onlyNull"] = Value::Null;
                }
                row
            })
            .collect::<Vec<_>>();
        let table = round_trip(&Value::Array(rows));
        assert_eq!(
            table[OPTIONAL_KEY],
            json!({"onlyNull": true, "late": true, "both": true})
        );
        assert_eq!(table[ENUM_KEY]["nullable"], json!(["some text", null]));
        assert_eq!(table[ENUM_KEY]["both"], json!([1, null]));
        assert_eq!(table[ENUM_KEY]["onlyNull"], json!([null]));
        assert!(table[ENUM_KEY].get("late").is_none());
        assert!(table[ENUM_KEY].get("id").is_none());
        assert_eq!(
            table["both"].as_array().unwrap()[6..10],
            json!([null, 0, 1, null]).as_array().unwrap()[..]
        );
        assert_eq!(
            table["late"].as_array().unwrap()[5..7],
            json!([null, 6000]).as_array().unwrap()[..]
        );
    }

    #[test]
    fn table_keeps_every_kind_of_value_and_row() {
        // Without an optional column a null is a null cell, and there is no marker.
        assert_eq!(
            round_trip(&json!([{"id": 1, "x": null}, {"id": 2, "x": 5}])),
            json!({"__ENUM__": {}, "id": [1, 2], "x": [null, 5]})
        );
        // Rows without any key count, the first one included.
        assert_eq!(
            round_trip(&json!([{}, {"id": 1}, {}])),
            json!({"__ENUM__": {}, "__OPTIONAL__": {"id": true}, "id": [null, 1, null]})
        );
        round_trip(&json!([
            {"v": 1, "__proto__": 1}, {"v": 1.0}, {"v": "1"}, {"v": true}, {"v": "true"},
            {"v": null}, {"v": "null"}, {"v": u64::MAX}, {"v": -0.1}, {"v": i64::MIN},
            {"v": []}, {"v": {}}, {"v": [null, {"a": 1}]}, {"v": {"b": null}},
            {"v": "\"\\\n\u{0}\u{1f600}トルコ"}, {"": 0, "a \"key\"\n": 1}
        ]));
        // Index lengths of one, two and three digits.
        let rows = (0..3000).map(|id| json!({"w": format!("value {}", id % 211)}));
        let table = round_trip(&Value::Array(rows.collect()));
        assert_eq!(table[ENUM_KEY]["w"].as_array().unwrap().len(), 211);
    }

    #[test]
    fn table_that_columns_cannot_stand_for_is_refused() {
        for (source, reason) in [
            ("[]", "no rows or no columns"),
            ("[{}, {}]", "no rows or no columns"),
            ("[{\"id\": 1}, 2]", "row 1 is not an object"),
            ("[{\"id\": 1}, null]", "row 1 is not an object"),
            ("[{\"id\": 1}, {\"__ENUM__\": {}}]", "reserved key __ENUM__"),
            ("[{\"__OPTIONAL__\": null}]", "reserved key __OPTIONAL__"),
            ("{\"id\": [1]}", "a JSON array"),
            ("null", "a JSON array"),
            ("[{\"id\": 1}, {\"id\"", "EOF"),
            ("[{\"id\": 1}] []", "trailing characters"),
        ] {
            let error = table_of(source.as_bytes(), MAX_TABLE_BYTES).unwrap_err();
            assert!(error.to_string().contains(reason), "{source}: {error}");
        }
    }

    #[test]
    fn table_writer_stops_at_its_memory_bound() {
        let rows = (0..5000)
            .map(|id| json!({"id": id, "name": format!("name {id}")}))
            .collect::<Vec<_>>();
        let source = serde_json::to_vec(&rows).unwrap();
        assert!(table_of(&source, 1024 * 1024).is_ok());
        let error = table_of(&source, 256 * 1024).unwrap_err().to_string();
        assert!(error.contains("more than 262144"), "{error}");
        // Many columns and few values: the absent cells count too, of one new
        // key per row and of a last row that would fill up 4 MB at once.
        let sparse = (0..1000)
            .map(|id| json!({ format!("key {id}"): 1 }))
            .collect::<Vec<_>>();
        let mut wide = vec![json!({"id": 1}); 1000];
        wide.push(Value::Object(
            (0..1000)
                .map(|id| (format!("key {id}"), json!(1)))
                .collect(),
        ));
        for rows in [sparse, wide] {
            let source = serde_json::to_vec(&rows).unwrap();
            let error = table_of(&source, 1024 * 1024).unwrap_err().to_string();
            assert!(error.contains("more than 1048576"), "{error}");
        }
    }

    #[test]
    fn only_jp_and_en_are_exported() {
        let exported = ServerRegion::ALL
            .into_iter()
            .filter(|region| exported_for(*region))
            .collect::<Vec<_>>();
        assert_eq!(exported, [ServerRegion::Jp, ServerRegion::En]);
    }

    #[test]
    fn unrepresentable_table_drops_only_its_outdated_export() {
        let dir = std::env::temp_dir().join(format!("haruki_compact_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cards.json"), "[{\"id\":1}]").unwrap();
        let source = dir.join("costume3ds.json");
        let target = dir.join("compactCostume3ds.json");
        let cards = HashSet::from(["compactCards.json".to_string()]);
        let both = HashSet::from(["compactCards.json".into(), "compactCostume3ds.json".into()]);
        let export = || ensure_exports(ServerRegion::En, &dir, None).unwrap();

        std::fs::write(&source, "[{\"id\":1,\"name\":\"a\"},{\"id\":2}]").unwrap();
        assert_eq!(export(), (true, both.clone()));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            r#"{"__ENUM__":{},"__OPTIONAL__":{"name":true},"id":[1,2],"name":["a",null]}"#
        );
        assert_eq!(export(), (false, both.clone()));

        std::fs::write(&source, "[{\"id\":1,\"__ENUM__\":2}]").unwrap();
        set_outdated(&target);
        assert_eq!(export(), (true, cards.clone()));
        // The originals and the other export; no temporary file is left.
        assert!(!target.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
        assert_eq!(export(), (false, cards));

        std::fs::write(&source, "[{\"id\":3}]").unwrap();
        assert_eq!(export(), (true, both));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bundle_that_ships_the_name_itself_wins() {
        let dir = std::env::temp_dir().join(format!("haruki_compact_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("compactCostume3ds.json");
        let shipped = "{\"id\":[1],\"__ENUM__\":{}}";
        std::fs::write(dir.join("costume3ds.json"), "[{\"id\":1}]").unwrap();
        std::fs::write(&target, shipped).unwrap();
        // As if the bundle had carried it before its source.
        set_outdated(&target);
        let bundle = HashSet::from(["costume3ds.json".into(), "compactCostume3ds.json".into()]);
        // Nor does a later poll, which knows no bundle, take it for outdated.
        for sources in [Some(&bundle), None] {
            assert!(!ensure_exports(ServerRegion::Jp, &dir, sources).unwrap().0);
            assert_eq!(std::fs::read_to_string(&target).unwrap(), shipped);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[ignore = "requires HARUKI_TEST_COMPACT_MASTER_DIR with a region's real catalogs"]
    fn real_catalog_round_trip() {
        let dir =
            std::path::PathBuf::from(std::env::var("HARUKI_TEST_COMPACT_MASTER_DIR").unwrap());
        for (source, target, shape) in EXPORTS {
            let source_path = dir.join(format!("{source}.json"));
            let target_path = dir.join(format!("{target}.json"));
            let started = std::time::Instant::now();
            write_export(&source_path, &target_path, shape).unwrap();
            let elapsed = started.elapsed();
            let original = std::fs::read(source_path).unwrap();
            let export = std::fs::read(target_path).unwrap();
            println!(
                "{source}: {} -> {} bytes in {elapsed:?}",
                original.len(),
                export.len()
            );
            let original: Value = serde_json::from_slice(&original).unwrap();
            let mut export: Value = serde_json::from_slice(&export).unwrap();
            match shape {
                Shape::Field(field) => {
                    for row in export.as_array_mut().unwrap() {
                        if row[field].get(ENUM_KEY).is_some() {
                            row[field] = restore(row[field].take());
                        }
                    }
                }
                Shape::Table => export = Value::Array(restore_table(&export)),
            }
            // Not `assert_eq!`, which would print both tables.
            assert!(export == original, "{source} differs");
        }
    }
}
