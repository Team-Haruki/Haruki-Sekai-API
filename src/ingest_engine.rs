use anyhow::{Context, Result};
use futures::StreamExt;
use sea_orm::sea_query::{Alias, Expr, ExprTrait, InsertStatement, Query};
use sea_orm::{ConnectionTrait, DatabaseConnection, TransactionTrait};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

// Structure of schema_info.json
#[derive(serde::Deserialize, serde::Serialize)]
struct TableInfo {
    name: String,
    columns: Vec<String>,
    #[serde(default)]
    unique_keys: Option<Vec<Vec<String>>>,
}

pub(crate) type ColumnTypeMap = HashMap<String, String>;
pub(crate) type UniqueKeys = Vec<Vec<String>>;
type SchemaMap = HashMap<String, (ColumnTypeMap, UniqueKeys)>;

/// Files ingested concurrently by default (defined with the config default).
pub use crate::config::DEFAULT_INGEST_CONCURRENCY;
/// Rows parsed per batch before they are turned into an INSERT.
pub(crate) const ROWS_PER_BATCH: usize = 2_000;
/// Estimated in-memory size (see [`approx_value_bytes`]) at which a batch is
/// cut before it reaches `ROWS_PER_BATCH`. Row counts alone do not bound
/// memory: `gachas.json` or `cards.json` are 35-48 MB in ~1-1.5k rows, so a
/// row-count batch was the whole file as a `Value` tree (several times its size),
/// copied again into typed values and the INSERT. With this cap, memory per
/// in-flight file is about `(CHANNEL_DEPTH + 2) * BATCH_BYTES` plus the typed
/// copy of one batch, whatever the file size.
pub(crate) const BATCH_BYTES: usize = 1024 * 1024;
/// Parsed batches allowed to queue ahead of the inserting side.
pub(crate) const CHANNEL_DEPTH: usize = 2;

/// Tables dropped from the schema long ago whose files are never ingested.
/// The generator would name a future characterProfiles model
/// `characterprofiles`, which this does not match. virtualItems was skipped here
/// too until JP 7.0.0 made it a resource type; it is a modeled table now.
pub(crate) fn is_legacy_skipped_table(table: &str) -> bool {
    table == "character_profiles"
}

/// The typed table map from `schema_info.json`: table -> (column -> type,
/// unique keys), plus the file-stem resolution rules.
pub struct MasterSchema {
    schema_map: SchemaMap,
    file_to_table: HashMap<String, String>,
    /// Canonical JSON of each table's schema entry (mapping fingerprints).
    entries: HashMap<String, String>,
}

impl MasterSchema {
    pub async fn load(path: &str) -> Result<Self> {
        let schema_json = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("Failed to read {path}"))?;
        Self::parse(&schema_json)
    }

    pub fn parse(schema_json: &str) -> Result<Self> {
        let tables: Vec<TableInfo> = serde_json::from_str(schema_json)?;

        let mut schema_map = HashMap::new();
        let mut file_to_table = HashMap::new();
        let mut entries = HashMap::new();

        for table in tables {
            let mut sorted_columns = table.columns.clone();
            sorted_columns.sort();
            entries.insert(
                table.name.clone(),
                serde_json::json!({
                    "columns": sorted_columns,
                    "unique_keys": table.unique_keys,
                })
                .to_string(),
            );
            let mut col_map = HashMap::new();
            for col_type_str in table.columns {
                if let Some((col, typ)) = col_type_str.split_once(':') {
                    col_map.insert(col.to_string(), typ.to_string());
                } else {
                    col_map.insert(col_type_str.clone(), "string".to_string());
                }
            }
            schema_map.insert(
                table.name.clone(),
                (col_map, table.unique_keys.clone().unwrap_or_default()),
            );

            // The plural rule shared with the generator (`sekai_schema::naming`):
            // the name and, for a name ending in `s`, its singular.
            for key in sekai_schema::naming::table_lookup_keys(&table.name) {
                file_to_table.insert(key, table.name.clone());
            }
        }

        Ok(Self {
            schema_map,
            file_to_table,
            entries,
        })
    }

    /// Table a master file stem maps to: the stem (lowercase, no
    /// underscores), else its plural forms `+s`, `+es`, `y`->`ies`
    /// (`sekai_schema::naming::resolve_stem`, the generator's rule).
    pub fn resolve_table_name(&self, file_name_without_ext: &str) -> Option<String> {
        sekai_schema::naming::resolve_stem(file_name_without_ext, |key| {
            self.file_to_table.get(key).map(String::as_str)
        })
        .map(str::to_string)
    }

    /// Column -> type map and unique keys of `table`.
    pub fn table(&self, table: &str) -> Option<&(ColumnTypeMap, UniqueKeys)> {
        self.schema_map.get(table)
    }

    /// Canonical JSON of `table`'s schema entry (columns sorted).
    pub fn entry_fingerprint(&self, table: &str) -> Option<&str> {
        self.entries.get(table).map(String::as_str)
    }

    pub fn table_names(&self) -> impl Iterator<Item = &str> {
        self.schema_map.keys().map(String::as_str)
    }
}

pub struct IngestionEngine {
    db: DatabaseConnection,
    schema: MasterSchema,
    concurrency: usize,
}

impl IngestionEngine {
    pub async fn new(db: DatabaseConnection) -> Result<Self> {
        Ok(Self {
            db,
            schema: MasterSchema::load("schema_info.json").await?,
            concurrency: DEFAULT_INGEST_CONCURRENCY,
        })
    }

    /// Number of files ingested at once (minimum 1).
    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency.max(1);
        self
    }

    fn resolve_table_name(&self, file_name_without_ext: &str) -> Option<String> {
        self.schema.resolve_table_name(file_name_without_ext)
    }

    /// Ingest all JSON files in `dir_path` for the given `region`, running up to
    /// `concurrency` files at once. Each file is processed in its own transaction
    /// (DELETE existing region rows → batch INSERT new rows), so a failure in one file
    /// does not roll back others. Rows are parsed and inserted in bounded batches,
    /// so a 50 MB table never has to be materialized whole.
    pub async fn ingest_master_data(&self, dir_path: &str, region: &str) -> Result<()> {
        let path = Path::new(dir_path);
        if !path.exists() || !path.is_dir() {
            warn!("Directory {} does not exist", dir_path);
            return Ok(());
        }

        let mut json_files: Vec<PathBuf> = Vec::new();
        let mut rd = tokio::fs::read_dir(path).await?;
        while let Some(entry) = rd.next_entry().await? {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("json") {
                json_files.push(p);
            }
        }

        // The connection pool queues transactions that exceed its
        // max_connections; no failures from contention.
        let failed_tables: Vec<String> = futures::stream::iter(json_files)
            .map(|p| async move {
                match self.ingest_file(&p, region).await {
                    Ok(()) => None,
                    Err(e) => {
                        warn!("Failed to ingest {}: {:#}", p.display(), e);
                        Some(p.display().to_string())
                    }
                }
            })
            .buffer_unordered(self.concurrency)
            .filter_map(|r| async move { r })
            .collect()
            .await;

        if !failed_tables.is_empty() {
            // Surface the failure to the caller. The master updater treats ingest
            // as best-effort (files on disk and the git mirror track the download,
            // not DB health) but records the failure and retries the ingest on its
            // next cron tick; the CLI reports it per region.
            anyhow::bail!(
                "ingestion failed for {} file(s): {:?}",
                failed_tables.len(),
                failed_tables
            );
        }
        info!("Successfully ingested all master data files for {}", region);
        Ok(())
    }

    async fn ingest_file(&self, path: &Path, region: &str) -> Result<()> {
        let Some(file_stem) = path.file_stem().and_then(|s| s.to_str()) else {
            warn!(
                "{} Skipping {}: non-UTF-8 filename",
                region.to_uppercase(),
                path.display()
            );
            return Ok(());
        };
        let table_name = match self.resolve_table_name(file_stem) {
            Some(t) => t,
            None => return Ok(()),
        };

        // Legacy hard skip kept on purpose (see `is_legacy_skipped_table`).
        if is_legacy_skipped_table(&table_name) {
            return Ok(());
        }

        let (db_cols, _unique_keys) = self.schema.table(&table_name).unwrap();
        let has_server_region = db_cols.contains_key("server_region");

        // Parse on the blocking pool, streaming the JSON array in row batches
        // through a bounded channel; the async side turns each batch into
        // INSERTs inside one transaction. Peak memory per file is a couple of
        // batches, independent of the table size.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Batch>(CHANNEL_DEPTH);
        let file = tokio::fs::File::open(path).await?.into_std().await;
        let db_cols_owned = db_cols.clone();
        let region_owned = region.to_string();
        let table_for_parse = table_name.clone();
        let parser = tokio::task::spawn_blocking(move || -> Result<usize> {
            let reader = std::io::BufReader::with_capacity(256 * 1024, file);
            let mut total = 0usize;
            stream_rows(reader, ROWS_PER_BATCH, |rows| {
                total += rows.len();
                let batch = build_batch(
                    &rows,
                    &table_for_parse,
                    &db_cols_owned,
                    &region_owned,
                    has_server_region,
                );
                if batch.rows.is_empty() {
                    return Ok(());
                }
                tx.blocking_send(batch)
                    .map_err(|_| anyhow::anyhow!("ingest receiver closed"))
            })?;
            Ok(total)
        });

        let result = self
            .insert_batches(&table_name, region, has_server_region, &mut rx)
            .await;
        // Drain so a parser blocked on a full channel can finish and report.
        drop(rx);
        let parsed = parser
            .await
            .map_err(|e| anyhow::anyhow!("ingest parse task: {e}"))?;
        // The transaction is committed only once the parser reports success:
        // a file that fails to parse after some batches were inserted rolls
        // back instead of replacing the region with a truncated row set.
        match (result, parsed) {
            (Err(e), _) => Err(e),
            (Ok(txn), Err(e)) => {
                drop(txn);
                Err(e.context(format!("parsing {}", path.display())))
            }
            (Ok(Some(txn)), Ok(_)) => txn.commit().await.context("Failed to commit transaction"),
            (Ok(None), Ok(_)) => Ok(()),
        }
    }

    /// Receive parsed batches and write them under one transaction, which is
    /// returned uncommitted (`None` when no batch arrived: an empty file
    /// leaves the table untouched, matching the previous whole-file
    /// behavior). The region DELETE only runs once the first batch arrives.
    async fn insert_batches(
        &self,
        table_name: &str,
        region: &str,
        has_server_region: bool,
        rx: &mut tokio::sync::mpsc::Receiver<Batch>,
    ) -> Result<Option<sea_orm::DatabaseTransaction>> {
        let Some(first) = rx.recv().await else {
            return Ok(None);
        };
        let txn = self
            .db
            .begin()
            .await
            .context("Failed to begin transaction")?;

        if has_server_region {
            let mut del = Query::delete();
            del.from_table(Alias::new(table_name))
                .and_where(Expr::col(Alias::new("server_region")).eq(region));
            txn.execute(&del)
                .await
                .context("Failed to delete existing region data")?;
        } else {
            let mut del = Query::delete();
            del.from_table(Alias::new(table_name));
            txn.execute(&del).await.context("Failed to clear table")?;
        }

        let mut next = Some(first);
        while let Some(batch) = next.take() {
            insert_batch(&txn, table_name, batch).await?;
            next = rx.recv().await;
        }
        Ok(Some(txn))
    }
}

/// One parsed row batch: the INSERT column list (derived from the keys
/// present in this batch) and the typed row values.
pub(crate) struct Batch {
    pub(crate) column_names: Vec<String>,
    pub(crate) rows: Vec<Vec<sea_orm::sea_query::SimpleExpr>>,
}

pub(crate) async fn insert_batch(
    txn: &impl ConnectionTrait,
    table_name: &str,
    batch: Batch,
) -> Result<()> {
    let mut insert_stmt = InsertStatement::new()
        .into_table(Alias::new(table_name))
        .to_owned();
    insert_stmt.columns(batch.column_names.iter().map(|n| Alias::new(n.as_str())));
    // PostgreSQL limits bind parameters to 65535 per query.
    // Divide by column count (minimum 1) to stay safely under the limit.
    let chunk_rows = (65_535 / batch.column_names.len().max(1)).clamp(1, 5_000);
    let mut rows_iter = batch.rows.into_iter();
    loop {
        let chunk: Vec<Vec<sea_orm::sea_query::SimpleExpr>> =
            rows_iter.by_ref().take(chunk_rows).collect();
        if chunk.is_empty() {
            break;
        }
        let mut stmt = insert_stmt.clone();
        for row in chunk {
            stmt.values_panic(row);
        }
        // Build, then drop the statement: its values are cloned into the
        // built statement, so holding both doubles the batch in memory.
        let built = txn.get_database_backend().build(&stmt);
        drop(stmt);
        txn.execute_raw(built)
            .await
            .context("Failed to execute batch insert")?;
    }
    Ok(())
}

/// Stream a JSON array from `reader`, handing `f` the elements in batches of
/// at most `batch_size` rows and about [`BATCH_BYTES`] of parsed values
/// (a single larger row is a batch of its own). Non-object elements are
/// passed through and filtered by the batch builder, as before. The last
/// (partial) batch is flushed at the end of the array.
pub(crate) fn stream_rows<R: std::io::Read>(
    reader: R,
    batch_size: usize,
    f: impl FnMut(Vec<Value>) -> Result<()>,
) -> Result<()> {
    stream_rows_bounded(reader, batch_size, BATCH_BYTES, f)
}

pub(crate) fn stream_rows_bounded<R: std::io::Read>(
    reader: R,
    batch_size: usize,
    batch_bytes: usize,
    f: impl FnMut(Vec<Value>) -> Result<()>,
) -> Result<()> {
    struct RowsVisitor<F> {
        batch_size: usize,
        batch_bytes: usize,
        f: F,
    }
    impl<'de, F: FnMut(Vec<Value>) -> Result<()>> serde::de::Visitor<'de> for RowsVisitor<F> {
        type Value = ();
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a JSON array of master rows")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            mut self,
            mut seq: A,
        ) -> std::result::Result<(), A::Error> {
            let mut buf = Vec::new();
            let mut bytes = 0usize;
            while let Some(row) = seq.next_element::<Value>()? {
                bytes += approx_value_bytes(&row);
                buf.push(row);
                if buf.len() >= self.batch_size || bytes >= self.batch_bytes {
                    (self.f)(std::mem::take(&mut buf)).map_err(serde::de::Error::custom)?;
                    bytes = 0;
                }
            }
            if !buf.is_empty() {
                (self.f)(buf).map_err(serde::de::Error::custom)?;
            }
            Ok(())
        }
    }
    let mut de = serde_json::Deserializer::from_reader(reader);
    serde::Deserializer::deserialize_seq(
        &mut de,
        RowsVisitor {
            batch_size,
            batch_bytes,
            f,
        },
    )?;
    de.end()?;
    Ok(())
}

/// Rough heap footprint of a parsed value (node sizes plus string and key
/// bytes, ignoring allocator slack): what batches are bounded by.
pub(crate) fn approx_value_bytes(value: &Value) -> usize {
    const NODE: usize = std::mem::size_of::<Value>();
    match value {
        Value::String(s) => NODE + s.len(),
        Value::Array(items) => NODE + items.iter().map(approx_value_bytes).sum::<usize>(),
        // Entry: key String, value, hash and index slot.
        Value::Object(map) => {
            NODE + map
                .iter()
                .map(|(k, v)| 40 + k.len() + approx_value_bytes(v))
                .sum::<usize>()
        }
        _ => NODE,
    }
}

/// CPU-bound work for one batch: map the keys present in these rows to DB
/// columns and build typed row values. Columns absent from every row of a
/// batch are omitted from that batch's INSERT (they take the column default,
/// NULL for every master table), which is how missing keys were handled
/// before batching as well.
pub(crate) fn build_batch(
    data: &[Value],
    table_name: &str,
    db_cols: &HashMap<String, String>,
    region: &str,
    has_server_region: bool,
) -> Batch {
    if data.is_empty() {
        return Batch {
            column_names: Vec::new(),
            rows: Vec::new(),
        };
    }

    let all_json_keys = collect_json_keys(data);
    let target_columns = map_target_columns(&all_json_keys, db_cols);

    let mut column_names: Vec<String> = target_columns.iter().map(|c| c.db_col.clone()).collect();
    if has_server_region {
        column_names.push("server_region".to_string());
    }

    let rows = build_rows(
        data,
        table_name,
        &target_columns,
        region,
        has_server_region,
        column_names.len(),
    );

    Batch { column_names, rows }
}

pub(crate) struct MappedCol {
    pub(crate) json_key: String,
    pub(crate) db_col: String,
    pub(crate) col_type: String,
}

pub(crate) fn collect_json_keys(data: &[Value]) -> Vec<String> {
    let mut keys = Vec::new();
    let mut seen = HashSet::new();
    for obj in data.iter().filter_map(Value::as_object) {
        for key in obj.keys() {
            if seen.insert(key.clone()) {
                keys.push(key.clone());
            }
        }
    }
    keys
}

pub(crate) fn map_target_columns(
    keys: &[String],
    db_cols: &HashMap<String, String>,
) -> Vec<MappedCol> {
    keys.iter()
        .filter_map(|json_key| {
            let normalized = match normalize_json_key(json_key).as_str() {
                "id" => "gameid".to_string(),
                other => other.to_string(),
            };
            let db_col = db_cols
                .keys()
                .find(|column| normalize_db_col(column) == normalized)?;
            Some(MappedCol {
                json_key: json_key.clone(),
                db_col: db_col.clone(),
                col_type: db_cols[db_col].clone(),
            })
        })
        .collect()
}

pub(crate) fn build_rows(
    data: &[Value],
    table_name: &str,
    target_columns: &[MappedCol],
    region: &str,
    has_server_region: bool,
    row_capacity: usize,
) -> Vec<Vec<sea_orm::sea_query::SimpleExpr>> {
    data.iter()
        .filter_map(Value::as_object)
        .map(|obj| {
            let mut row = Vec::with_capacity(row_capacity);
            for column in target_columns {
                let value = obj.get(&column.json_key).unwrap_or(&Value::Null);
                row.push(
                    json_to_sea_value_for_column(
                        table_name,
                        obj,
                        &column.db_col,
                        value,
                        &column.col_type,
                    )
                    .into(),
                );
            }
            if has_server_region {
                let region_value: sea_orm::sea_query::Value = region.into();
                row.push(region_value.into());
            }
            row
        })
        .collect()
}

fn normalize_json_key(key: &str) -> String {
    key.trim_start_matches('_').to_lowercase().replace("_", "")
}

fn normalize_db_col(col: &str) -> String {
    col.to_lowercase().replace("_", "")
}

fn json_to_sea_value_for_column(
    table_name: &str,
    obj: &serde_json::Map<String, Value>,
    db_col: &str,
    val: &Value,
    col_type: &str,
) -> sea_orm::sea_query::Value {
    if table_name == "cards" && db_col == "assetbundle_name" {
        if let Some(assetbundle_name) = preferred_card_assetbundle_name(obj, val) {
            return assetbundle_name.into();
        }
    }
    if table_name == "cards" && db_col == "card_parameters" {
        if let Some(compact) = compact_card_parameters(val) {
            return json_to_sea_value(&compact, col_type);
        }
    }

    json_to_sea_value(val, col_type)
}

/// The generic conversion's output on a fixed probe set, as text: how JSON
/// keys map onto columns (`map_target_columns`) and what every column type
/// makes of every JSON value shape (`json_to_sea_value_for_column`, on a table
/// without a transform). `ingest::engine_version` pins its SHA-256: a change
/// here is a change of what every table is written as, and must be recorded
/// as an engine revision (rewrite everything) or as equivalent (no rewrite).
#[cfg(test)]
pub(crate) fn conversion_probe() -> String {
    use sea_orm::sea_query::Value as V;
    fn render(value: &V) -> String {
        match value {
            V::BigInt(v) => format!("bigint:{v:?}"),
            V::Double(v) => format!("double:{v:?}"),
            V::Bool(v) => format!("bool:{v:?}"),
            V::String(v) => format!("string:{v:?}"),
            V::Json(v) => format!(
                "json:{}",
                v.as_ref().map_or("None".to_string(), |j| j.to_string())
            ),
            other => format!("other:{other:?}"),
        }
    }
    let mut out = String::new();
    let columns: HashMap<String, String> = [
        ("game_id", "int64"),
        ("seq", "int64"),
        ("assetbundle_name", "string"),
        ("costume3_d_id", "int64"),
        ("power1_bonus_rate", "float64"),
        ("is_medal_displayed", "bool"),
        ("card_parameters", "json.RawMessage"),
    ]
    .into_iter()
    .map(|(c, t)| (c.to_string(), t.to_string()))
    .collect();
    let keys: Vec<String> = [
        "id",
        "_id",
        "Id",
        "gameId",
        "seq",
        "assetbundleName",
        "assetbundle_name",
        "costume3dId",
        "power1BonusRate",
        "IsMedalDisplayed",
        "cardParameters",
        "serverRegion",
        "unknownKey",
        "__ENUM__",
    ]
    .map(str::to_string)
    .to_vec();
    for mapped in map_target_columns(&keys, &columns) {
        out.push_str(&format!(
            "key {} -> {}:{}\n",
            mapped.json_key, mapped.db_col, mapped.col_type
        ));
    }
    let values: Vec<Value> = serde_json::from_str(
        r#"[null, true, false, 0, -1, 7, 9223372036854775807, 18446744073709551615,
            -9223372036854775808, 1.5, -0.25, 1e300, "12", " 7 ", "1.25", "true",
            " false ", "x", "", [], [1, "a"], {}, {"a": 1, "b": [null]}]"#,
    )
    .expect("probe values");
    let empty = serde_json::Map::new();
    for col_type in [
        "int64",
        "int32",
        "int",
        "float64",
        "float32",
        "float",
        "bool",
        "string",
        "json.RawMessage",
        "other",
    ] {
        for value in &values {
            let converted = json_to_sea_value_for_column("probe", &empty, "c", value, col_type);
            out.push_str(&format!("{col_type} {value} -> {}\n", render(&converted)));
        }
    }
    out
}

/// Tag of the per-table value transforms `build_rows` applies beyond the
/// generic conversion, folded into the registry ingest's mapping hash so a
/// change rewrites only that table. Change a tag whenever its transform's
/// output changes; `None` keeps a table's mapping hash as it was.
pub(crate) fn table_transform_tag(table_name: &str) -> Option<&'static str> {
    match table_name {
        "cards" => Some("cards.card_parameters=compact-v1"),
        _ => None,
    }
}

const CARD_PARAMETER_ROW_KEYS: [&str; 5] =
    ["id", "cardId", "cardLevel", "cardParameterType", "power"];

/// The CP servers' (JP/EN) `cardParameters` rows
/// `[{cardLevel, cardParameterType, power, id, cardId}, ...]` in the shape the
/// Nuverse servers (CN/TW/KR) ship: `{"param1": [power at level 1, 2, ...], ...}`.
/// `None` (store the value as it is) unless every row has exactly those keys,
/// an integer level and power and a string type, and every type's levels are
/// exactly 1..n without duplicates.
fn compact_card_parameters(val: &Value) -> Option<Value> {
    let rows = val.as_array().filter(|rows| !rows.is_empty())?;
    let mut by_type: std::collections::BTreeMap<&str, Vec<(u64, i64)>> =
        std::collections::BTreeMap::new();
    for row in rows {
        let row = row.as_object()?;
        if row.len() != CARD_PARAMETER_ROW_KEYS.len()
            || !CARD_PARAMETER_ROW_KEYS.iter().all(|k| row.contains_key(*k))
        {
            return None;
        }
        let level = row.get("cardLevel")?.as_u64()?;
        let parameter_type = row.get("cardParameterType")?.as_str()?;
        let power = row.get("power")?.as_i64()?;
        by_type
            .entry(parameter_type)
            .or_default()
            .push((level, power));
    }
    let mut out = serde_json::Map::with_capacity(by_type.len());
    for (parameter_type, mut levels) in by_type {
        levels.sort_unstable_by_key(|(level, _)| *level);
        if !levels
            .iter()
            .enumerate()
            .all(|(i, (level, _))| *level == i as u64 + 1)
        {
            return None;
        }
        out.insert(
            parameter_type.to_string(),
            Value::Array(levels.into_iter().map(|(_, p)| Value::from(p)).collect()),
        );
    }
    Some(Value::Object(out))
}

fn preferred_card_assetbundle_name(
    obj: &serde_json::Map<String, Value>,
    fallback: &Value,
) -> Option<String> {
    if let Some(archive_display_type) = obj.get("archiveDisplayType").and_then(Value::as_str) {
        if is_card_resource_name(archive_display_type) {
            return Some(archive_display_type.to_string());
        }
    }

    fallback
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
}

fn is_card_resource_name(value: &str) -> bool {
    let value = value.trim();
    let Some(rest) = value.strip_prefix("res") else {
        return false;
    };
    let Some((character_part, card_part)) = rest.split_once("_no") else {
        return false;
    };

    !character_part.is_empty()
        && !card_part.is_empty()
        && character_part.bytes().all(|b| b.is_ascii_digit())
        && card_part.bytes().all(|b| b.is_ascii_digit())
}

fn json_to_sea_value(val: &Value, col_type: &str) -> sea_orm::sea_query::Value {
    if col_type == "json.RawMessage" {
        return if val.is_null() {
            sea_orm::sea_query::Value::Json(None)
        } else {
            sea_orm::sea_query::Value::Json(Some(Box::new(val.clone())))
        };
    }
    if val.is_null() {
        return null_value_for_col_type(col_type);
    }

    match col_type {
        "int64" | "int32" | "int" => integer_value(val),
        "float64" | "float32" | "float" => float_value(val),
        "bool" => bool_value(val),
        "string" => string_value(val),
        _ => inferred_value(val),
    }
}

fn integer_value(val: &Value) -> sea_orm::sea_query::Value {
    match val {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .map(Into::into)
            .unwrap_or_else(|| sea_orm::sea_query::Value::BigInt(None)),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .ok()
            .map(Into::into)
            .unwrap_or_else(|| sea_orm::sea_query::Value::BigInt(None)),
        _ => sea_orm::sea_query::Value::BigInt(None),
    }
}

fn float_value(val: &Value) -> sea_orm::sea_query::Value {
    match val {
        Value::Number(n) => n
            .as_f64()
            .map(Into::into)
            .unwrap_or_else(|| sea_orm::sea_query::Value::Double(None)),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .ok()
            .map(Into::into)
            .unwrap_or_else(|| sea_orm::sea_query::Value::Double(None)),
        _ => sea_orm::sea_query::Value::Double(None),
    }
}

fn bool_value(val: &Value) -> sea_orm::sea_query::Value {
    match val {
        Value::Bool(b) => (*b).into(),
        Value::String(s) => s
            .trim()
            .parse::<bool>()
            .ok()
            .map(Into::into)
            .unwrap_or_else(|| sea_orm::sea_query::Value::Bool(None)),
        _ => sea_orm::sea_query::Value::Bool(None),
    }
}

fn string_value(val: &Value) -> sea_orm::sea_query::Value {
    match val {
        Value::String(s) => s.as_str().into(),
        Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
            serde_json::to_string(val).unwrap_or_default().into()
        }
        Value::Null => sea_orm::sea_query::Value::String(None),
    }
}

fn inferred_value(val: &Value) -> sea_orm::sea_query::Value {
    match val {
        Value::Bool(b) => (*b).into(),
        Value::Number(n) => n
            .as_i64()
            .map(Into::into)
            .or_else(|| n.as_f64().map(Into::into))
            .unwrap_or_else(|| n.to_string().into()),
        Value::String(s) => s.as_str().into(),
        Value::Array(_) | Value::Object(_) => {
            sea_orm::sea_query::Value::Json(Some(Box::new(val.clone())))
        }
        Value::Null => sea_orm::sea_query::Value::Json(None),
    }
}

fn null_value_for_col_type(col_type: &str) -> sea_orm::sea_query::Value {
    match col_type {
        "int64" | "int32" | "int" => sea_orm::sea_query::Value::BigInt(None),
        "float64" | "float32" | "float" => sea_orm::sea_query::Value::Double(None),
        "bool" => sea_orm::sea_query::Value::Bool(None),
        "string" => sea_orm::sea_query::Value::String(None),
        _ => sea_orm::sea_query::Value::Json(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectOptions, Database};
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn prefers_archive_display_type_for_card_assetbundle_name() {
        let obj = json!({
            "assetbundleName": "localized title",
            "archiveDisplayType": "res017_no037"
        })
        .as_object()
        .unwrap()
        .clone();

        let value = json_to_sea_value_for_column(
            "cards",
            &obj,
            "assetbundle_name",
            obj.get("assetbundleName").unwrap(),
            "string",
        );

        match value {
            sea_orm::sea_query::Value::String(Some(s)) => assert_eq!(&*s, "res017_no037"),
            other => panic!("unexpected value: {other:?}"),
        }
    }

    fn fixture_cards() -> Vec<Value> {
        serde_json::from_str(include_str!("testdata/ingest_fixture/cards.json")).unwrap()
    }

    fn card_parameters_column(table: &str, card: &Value) -> Value {
        let obj = card.as_object().unwrap();
        let val = obj.get("cardParameters").unwrap_or(&Value::Null);
        match json_to_sea_value_for_column(table, obj, "card_parameters", val, "json.RawMessage") {
            sea_orm::sea_query::Value::Json(Some(v)) => *v,
            other => panic!("unexpected value: {other:?}"),
        }
    }

    fn jp_rows(params: &[(&str, &[i64])]) -> Value {
        let mut rows = Vec::new();
        let mut id = 0;
        for (parameter_type, powers) in params {
            for (i, power) in powers.iter().enumerate() {
                id += 1;
                rows.push(json!({"id": id, "cardId": 1, "cardLevel": i + 1,
                    "cardParameterType": parameter_type, "power": power}));
            }
        }
        Value::Array(rows)
    }

    #[test]
    fn jp_card_parameters_become_the_cn_shape() {
        // Card 1's `card_parameters` as the CN master ships it (ingested
        // unchanged): the JP rows of the same card must compact to it.
        let cn = json!({
            "param1": [1065, 1149, 1233, 1317, 1401, 1485, 1569, 1653, 1737, 1821,
                       1906, 1990, 2074, 2158, 2242, 2326, 2410, 2494, 2578, 2663],
            "param2": [930, 1003, 1076, 1150, 1223, 1297, 1370, 1443, 1517, 1590,
                       1664, 1737, 1811, 1884, 1957, 2031, 2104, 2178, 2251, 2325],
            "param3": [1035, 1116, 1198, 1280, 1361, 1443, 1525, 1606, 1688, 1770,
                       1851, 1933, 2015, 2096, 2178, 2260, 2341, 2423, 2505, 2587]
        });
        let cards = fixture_cards();
        let card1 = cards.iter().find(|c| c["id"] == 1).unwrap();
        assert!(card1["cardParameters"].is_array());
        let compact = card_parameters_column("cards", card1);
        assert_eq!(compact, cn);
        assert_eq!(
            serde_json::to_string(&compact).unwrap(),
            serde_json::to_string(&cn).unwrap()
        );
        // The CN value itself passes through untouched.
        let cn_card = json!({"id": 1, "cardParameters": cn.clone()});
        assert_eq!(card_parameters_column("cards", &cn_card), cn);

        for card in &cards {
            let compact = card_parameters_column("cards", card);
            let rows = card["cardParameters"].as_array().unwrap();
            let obj = compact.as_object().unwrap();
            assert_eq!(
                obj.keys().collect::<Vec<_>>(),
                ["param1", "param2", "param3"]
            );
            let mut expected: std::collections::BTreeMap<&str, Vec<(u64, i64)>> =
                Default::default();
            for row in rows {
                expected
                    .entry(row["cardParameterType"].as_str().unwrap())
                    .or_default()
                    .push((
                        row["cardLevel"].as_u64().unwrap(),
                        row["power"].as_i64().unwrap(),
                    ));
            }
            for (parameter_type, mut levels) in expected {
                levels.sort();
                let powers: Vec<Value> = levels.into_iter().map(|(_, p)| p.into()).collect();
                assert_eq!(obj[parameter_type], Value::Array(powers));
            }
            // Max power per attribute (what readers take) is unchanged.
            for parameter_type in ["param1", "param2", "param3"] {
                let row_max = rows
                    .iter()
                    .filter(|r| r["cardParameterType"] == parameter_type)
                    .map(|r| r["power"].as_i64().unwrap())
                    .max();
                let compact_max = obj[parameter_type]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| p.as_i64().unwrap())
                    .max();
                assert_eq!(row_max, compact_max);
            }
        }
    }

    #[test]
    fn card_parameters_are_ordered_by_level_and_type() {
        let mut rows = jp_rows(&[("param2", &[20, 21, 22]), ("param1", &[10, 11, 12])]);
        rows.as_array_mut().unwrap().reverse();
        assert_eq!(
            compact_card_parameters(&rows),
            Some(json!({"param1": [10, 11, 12], "param2": [20, 21, 22]}))
        );
        let compact = compact_card_parameters(&rows).unwrap();
        assert_eq!(
            compact.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["param1", "param2"]
        );
        // Types need not have the same number of levels.
        assert_eq!(
            compact_card_parameters(&jp_rows(&[("param1", &[1, 2]), ("param2", &[3])])),
            Some(json!({"param1": [1, 2], "param2": [3]}))
        );
    }

    #[test]
    fn malformed_card_parameters_are_stored_unchanged() {
        let card = |params: Value| json!({"id": 1, "cardParameters": params});
        let mut cases = vec![
            json!([]),
            json!(null),
            json!("param1"),
            json!([1, 2, 3]),
            json!({"param1": [1, 2, 3]}),
            json!({}),
        ];
        let edit = |f: &dyn Fn(&mut Vec<Value>)| {
            let mut rows = jp_rows(&[("param1", &[10, 11, 12]), ("param2", &[20, 21, 22])]);
            f(rows.as_array_mut().unwrap());
            rows
        };
        // A gap in the levels.
        cases.push(edit(&|r| {
            r.remove(1);
        }));
        // Levels not starting at 1.
        cases.push(edit(&|r| {
            for row in r.iter_mut() {
                row["cardLevel"] = (row["cardLevel"].as_u64().unwrap() + 1).into();
            }
        }));
        // A duplicate level (the type then has 1, 2, 2, 3).
        cases.push(edit(&|r| {
            let dup = r[1].clone();
            r.push(dup);
        }));
        // A level 0.
        cases.push(edit(&|r| r[0]["cardLevel"] = json!(0)));
        // Missing fields.
        for key in CARD_PARAMETER_ROW_KEYS {
            cases.push(edit(&|r| {
                r[2].as_object_mut().unwrap().remove(key);
            }));
        }
        // An unknown field.
        cases.push(edit(&|r| r[0]["bonus"] = json!(1)));
        // Wrong value types.
        cases.push(edit(&|r| r[0]["power"] = json!(10.5)));
        cases.push(edit(&|r| r[0]["power"] = json!("10")));
        cases.push(edit(&|r| r[0]["power"] = json!(null)));
        cases.push(edit(&|r| r[0]["cardLevel"] = json!("1")));
        cases.push(edit(&|r| r[0]["cardLevel"] = json!(-1)));
        cases.push(edit(&|r| r[0]["cardParameterType"] = json!(1)));
        // A row that is not an object.
        cases.push(edit(&|r| r.push(json!(null))));

        for params in cases {
            assert_eq!(compact_card_parameters(&params), None, "{params}");
            let value = json_to_sea_value_for_column(
                "cards",
                card(params.clone()).as_object().unwrap(),
                "card_parameters",
                &params,
                "json.RawMessage",
            );
            let stored = match value {
                sea_orm::sea_query::Value::Json(v) => v.map(|v| *v).unwrap_or(Value::Null),
                other => panic!("unexpected value: {other:?}"),
            };
            assert_eq!(stored, params);
        }
    }

    #[test]
    fn card_parameters_compact_only_in_cards() {
        let rows = jp_rows(&[("param1", &[10, 11])]);
        let card = json!({"id": 1, "cardParameters": rows.clone()});
        assert_eq!(card_parameters_column("othercards", &card), rows);
        assert_eq!(
            card_parameters_column("cards", &card),
            json!({"param1": [10, 11]})
        );

        let db_cols = HashMap::from([
            ("game_id".to_string(), "int64".to_string()),
            ("card_parameters".to_string(), "json.RawMessage".to_string()),
        ]);
        let batch = build_batch(std::slice::from_ref(&card), "cards", &db_cols, "jp", true);
        let at = batch
            .column_names
            .iter()
            .position(|c| c == "card_parameters")
            .unwrap();
        let expected: sea_orm::sea_query::SimpleExpr =
            sea_orm::sea_query::Value::Json(Some(Box::new(json!({"param1": [10, 11]})))).into();
        assert_eq!(batch.rows[0][at], expected);

        assert_eq!(
            table_transform_tag("cards"),
            Some("cards.card_parameters=compact-v1")
        );
        assert_eq!(table_transform_tag("musics"), None);
    }

    #[test]
    fn invalid_scalar_values_become_null_for_typed_columns() {
        let int_from_text = json_to_sea_value(&json!("not an integer"), "int64");
        let int_from_object = json_to_sea_value(&json!({"param1": [1, 2, 3]}), "int64");

        assert!(matches!(
            int_from_text,
            sea_orm::sea_query::Value::BigInt(None)
        ));
        assert!(matches!(
            int_from_object,
            sea_orm::sea_query::Value::BigInt(None)
        ));
    }

    #[tokio::test]
    #[ignore] // Requires a running local Postgres; run with: cargo test -- --ignored
    async fn test_direct_ingestion() -> anyhow::Result<()> {
        let mut opt =
            ConnectOptions::new("postgres://haruki:sekai@localhost:5432/master_data".to_owned());
        opt.max_connections(5)
            .min_connections(1)
            .connect_timeout(Duration::from_secs(5))
            .idle_timeout(Duration::from_secs(8));

        let db = Database::connect(opt).await?;
        let engine = IngestionEngine::new(db).await?;

        println!("Ingesting jp region data...");
        engine.ingest_master_data("master_data/jp", "jp").await?;
        Ok(())
    }

    #[test]
    fn test_normalize_json_key_trims_leading_underscore() {
        assert_eq!(normalize_json_key("_assetbundleName"), "assetbundlename");
        assert_eq!(normalize_json_key("assetbundleName"), "assetbundlename");
        assert_eq!(normalize_db_col("assetbundle_name"), "assetbundlename");
    }

    #[test]
    fn builds_insert_columns_rows_and_region() {
        let mut columns = HashMap::new();
        columns.insert("game_id".to_string(), "int64".to_string());
        columns.insert("display_name".to_string(), "string".to_string());
        columns.insert("enabled".to_string(), "bool".to_string());
        columns.insert("server_region".to_string(), "string".to_string());

        let data: Vec<Value> = serde_json::from_str(
            r#"[{"id":1,"displayName":"A","enabled":true},{"id":"2","displayName":"B"},null]"#,
        )
        .unwrap();
        let batch = build_batch(&data, "items", &columns, "jp", true);

        assert!(batch.column_names.contains(&"game_id".to_string()));
        assert!(batch.column_names.contains(&"display_name".to_string()));
        assert!(batch.column_names.contains(&"enabled".to_string()));
        assert_eq!(batch.column_names.last().unwrap(), "server_region");
        assert_eq!(batch.rows.len(), 2);
        let empty = build_batch(&[], "items", &columns, "jp", true);
        assert!(empty.column_names.is_empty() && empty.rows.is_empty());
    }

    #[test]
    fn music_difficulties_keep_plus_separate_from_the_numeric_level() {
        use sea_orm::sea_query::{SimpleExpr, Value as SqlValue};

        let schema = MasterSchema::parse(include_str!("../schema_info.json")).unwrap();
        let table = schema.resolve_table_name("musicDifficulties").unwrap();
        let (columns, _) = schema.table(&table).unwrap();
        let data = [
            json!({"playLevel": 29, "isPlus": true}),
            json!({"playLevel": 29, "isPlus": false}),
            json!({"playLevel": 29}),
        ];
        let batch = build_batch(&data, &table, columns, "jp", true);
        let index = |name: &str| batch.column_names.iter().position(|c| c == name).unwrap();
        assert_eq!(batch.rows.len(), data.len());
        for (row, flag) in batch.rows.iter().zip([Some(true), Some(false), None]) {
            assert_eq!(
                row[index("play_level")],
                SimpleExpr::Value(SqlValue::BigInt(Some(29)))
            );
            assert_eq!(
                row[index("is_plus")],
                SimpleExpr::Value(SqlValue::Bool(flag))
            );
        }
    }

    #[test]
    fn large_rows_cut_batches_by_size_not_only_by_count() {
        // 300 rows of ~20 KB each: one row-count batch would be the whole
        // file; the size cap splits it and keeps every row, in order.
        let big = "x".repeat(20_000);
        let rows: Vec<Value> = (0..300).map(|i| json!({"id": i, "blob": big})).collect();
        let json = serde_json::to_vec(&rows).unwrap();
        let row_bytes = approx_value_bytes(&rows[0]);
        assert!(row_bytes > 20_000);
        let cap = 100 * row_bytes;
        let mut sizes = Vec::new();
        let mut seen = 0;
        stream_rows_bounded(std::io::Cursor::new(json), ROWS_PER_BATCH, cap, |batch| {
            let bytes: usize = batch.iter().map(approx_value_bytes).sum();
            assert!(bytes <= cap, "batch of {bytes} bytes over the {cap} cap");
            for row in &batch {
                assert_eq!(row["id"], json!(seen));
                seen += 1;
            }
            sizes.push(batch.len());
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, 300);
        assert_eq!(sizes, vec![100, 100, 100]);

        // A row larger than the cap is a batch of its own.
        let mut sizes = Vec::new();
        let json = serde_json::to_vec(&rows[..3]).unwrap();
        stream_rows_bounded(std::io::Cursor::new(json), ROWS_PER_BATCH, 1, |batch| {
            sizes.push(batch.len());
            Ok(())
        })
        .unwrap();
        assert_eq!(sizes, vec![1, 1, 1]);
    }

    #[test]
    fn streams_rows_in_bounded_batches_and_rejects_bad_json() {
        let json = r#"[{"id":1},{"id":2},{"id":3},null,{"id":5}]"#;
        let mut batches = Vec::new();
        stream_rows(std::io::Cursor::new(json), 2, |rows| {
            batches.push(rows);
            Ok(())
        })
        .unwrap();
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].len(), 2);
        assert_eq!(batches[2], vec![json!({"id": 5})]);

        let mut none = 0;
        stream_rows(std::io::Cursor::new("[]"), 2, |_| {
            none += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(none, 0);

        assert!(stream_rows(std::io::Cursor::new("invalid"), 2, |_| Ok(())).is_err());
        assert!(stream_rows(std::io::Cursor::new(r#"{"a":1}"#), 2, |_| Ok(())).is_err());
        assert!(stream_rows(std::io::Cursor::new("[1,2] trailing"), 2, |_| Ok(())).is_err());
        // A truncated array fails after the complete batches were delivered.
        let mut seen = 0;
        assert!(stream_rows(std::io::Cursor::new("[1,2,3"), 2, |rows| {
            seen += rows.len();
            Ok(())
        })
        .is_err());
        assert_eq!(seen, 2);
        // Callback errors propagate.
        assert!(stream_rows(std::io::Cursor::new("[1]"), 1, |_| {
            anyhow::bail!("stop")
        })
        .is_err());
    }

    #[test]
    fn collects_unique_keys_and_maps_known_columns() {
        let data = vec![
            json!({"id": 1, "displayName": "A"}),
            json!({"id": 2, "extra": 3}),
        ];
        assert_eq!(collect_json_keys(&data), vec!["id", "displayName", "extra"]);

        let mut columns = HashMap::new();
        columns.insert("game_id".to_string(), "int64".to_string());
        columns.insert("display_name".to_string(), "string".to_string());
        let mapped = map_target_columns(&collect_json_keys(&data), &columns);
        assert_eq!(mapped.len(), 2);
        assert!(mapped.iter().any(|column| column.db_col == "game_id"));
        assert!(mapped.iter().any(|column| column.db_col == "display_name"));
    }

    #[test]
    fn card_resource_name_validation_and_fallbacks() {
        assert!(is_card_resource_name("res017_no037"));
        for invalid in ["", "res_no1", "res1_no", "foo1_no2", "resx_no2", "res1_nox"] {
            assert!(!is_card_resource_name(invalid), "{invalid}");
        }

        let valid = json!({"archiveDisplayType": "res001_no002"});
        assert_eq!(
            preferred_card_assetbundle_name(valid.as_object().unwrap(), &Value::Null).as_deref(),
            Some("res001_no002")
        );
        let fallback = json!({"archiveDisplayType": "archive"});
        assert_eq!(
            preferred_card_assetbundle_name(fallback.as_object().unwrap(), &json!("bundle"))
                .as_deref(),
            Some("bundle")
        );
        assert_eq!(
            preferred_card_assetbundle_name(fallback.as_object().unwrap(), &json!("   ")),
            None
        );
    }

    #[test]
    fn converts_every_supported_column_value_shape() {
        use sea_orm::sea_query::Value as SeaValue;

        assert!(matches!(
            json_to_sea_value(&Value::Null, "int32"),
            SeaValue::BigInt(None)
        ));
        assert!(matches!(
            json_to_sea_value(&Value::Null, "float"),
            SeaValue::Double(None)
        ));
        assert!(matches!(
            json_to_sea_value(&Value::Null, "bool"),
            SeaValue::Bool(None)
        ));
        assert!(matches!(
            json_to_sea_value(&Value::Null, "string"),
            SeaValue::String(None)
        ));
        assert!(matches!(
            json_to_sea_value(&Value::Null, "unknown"),
            SeaValue::Json(None)
        ));
        assert!(matches!(
            json_to_sea_value(&Value::Null, "json.RawMessage"),
            SeaValue::Json(None)
        ));
        assert!(matches!(
            json_to_sea_value(&json!({"x": 1}), "json.RawMessage"),
            SeaValue::Json(Some(_))
        ));

        assert!(matches!(
            integer_value(&json!(12)),
            SeaValue::BigInt(Some(12))
        ));
        assert!(matches!(
            integer_value(&json!(" 13 ")),
            SeaValue::BigInt(Some(13))
        ));
        assert!(matches!(
            integer_value(&json!(true)),
            SeaValue::BigInt(None)
        ));
        assert!(matches!(float_value(&json!(1.5)), SeaValue::Double(Some(v)) if v == 1.5));
        assert!(matches!(float_value(&json!(" 2.5 ")), SeaValue::Double(Some(v)) if v == 2.5));
        assert!(matches!(float_value(&json!([])), SeaValue::Double(None)));
        assert!(matches!(
            bool_value(&json!(true)),
            SeaValue::Bool(Some(true))
        ));
        assert!(matches!(
            bool_value(&json!(" false ")),
            SeaValue::Bool(Some(false))
        ));
        assert!(matches!(bool_value(&json!(0)), SeaValue::Bool(None)));

        assert!(matches!(string_value(&json!("text")), SeaValue::String(Some(v)) if &*v == "text"));
        assert!(matches!(
            string_value(&json!([1, 2])),
            SeaValue::String(Some(_))
        ));
        assert!(matches!(
            inferred_value(&json!(true)),
            SeaValue::Bool(Some(true))
        ));
        assert!(matches!(
            inferred_value(&json!(7)),
            SeaValue::BigInt(Some(7))
        ));
        assert!(matches!(inferred_value(&json!(1.25)), SeaValue::Double(Some(v)) if v == 1.25));
        assert!(matches!(
            inferred_value(&json!("s")),
            SeaValue::String(Some(_))
        ));
        assert!(matches!(
            inferred_value(&json!({"x": 1})),
            SeaValue::Json(Some(_))
        ));
    }

    /// End-to-end against an in-memory SQLite: batches cross the
    /// ROWS_PER_BATCH boundary, per-batch column sets differ, a broken file
    /// rolls back, and an empty file leaves the table alone.
    #[tokio::test]
    async fn ingests_in_batches_with_rollback_and_empty_file_semantics() {
        use sea_orm::Statement;
        let mut opt = ConnectOptions::new("sqlite::memory:".to_string());
        opt.max_connections(1);
        let db = Database::connect(opt).await.unwrap();
        db.execute_unprepared(
            "CREATE TABLE bonds (game_id INTEGER, group_id INTEGER, character_id1 INTEGER, \
             character_id2 INTEGER, server_region TEXT)",
        )
        .await
        .unwrap();
        let engine = IngestionEngine::new(db.clone()).await.unwrap();
        let root = std::env::temp_dir().join(format!("haruki_ingest_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let count = |region: &'static str| {
            let db = db.clone();
            async move {
                let row = db
                    .query_one_raw(Statement::from_string(
                        db.get_database_backend(),
                        format!(
                            "SELECT COUNT(*) AS n, SUM(character_id2 IS NULL) AS nulls FROM bonds \
                             WHERE server_region = '{region}'"
                        ),
                    ))
                    .await
                    .unwrap()
                    .unwrap();
                (
                    row.try_get::<i64>("", "n").unwrap(),
                    row.try_get::<i64>("", "nulls").unwrap(),
                )
            }
        };

        // Rows 0..2500 carry characterId2, the rest do not: the second batch's
        // INSERT omits that column and those rows read back NULL.
        let total = ROWS_PER_BATCH * 2 + 500;
        let rows: Vec<Value> = (0..total)
            .map(|i| {
                if i < 2500 {
                    json!({"id": i, "groupId": 1, "characterId1": 1, "characterId2": 2})
                } else {
                    json!({"id": i, "groupId": 1, "characterId1": 1})
                }
            })
            .collect();
        std::fs::write(root.join("bonds.json"), serde_json::to_vec(&rows).unwrap()).unwrap();
        engine
            .ingest_master_data(root.to_str().unwrap(), "jp")
            .await
            .unwrap();
        assert_eq!(count("jp").await, (total as i64, (total - 2500) as i64));

        // Re-ingest replaces the region's rows only.
        std::fs::write(root.join("bonds.json"), r#"[{"id": 1, "groupId": 9}]"#).unwrap();
        engine
            .ingest_master_data(root.to_str().unwrap(), "en")
            .await
            .unwrap();
        engine
            .ingest_master_data(root.to_str().unwrap(), "jp")
            .await
            .unwrap();
        assert_eq!(count("jp").await, (1, 1));
        assert_eq!(count("en").await, (1, 1));

        // A truncated file fails and the transaction rolls back.
        std::fs::write(root.join("bonds.json"), r#"[{"id": 1}, {"id": 2"#).unwrap();
        assert!(engine
            .ingest_master_data(root.to_str().unwrap(), "jp")
            .await
            .is_err());
        assert_eq!(count("jp").await, (1, 1));
        // Same when the failure comes after whole batches were already
        // inserted: nothing of the truncated file may survive.
        let mut big = serde_json::to_vec(
            &(0..ROWS_PER_BATCH + 500)
                .map(|i| json!({"id": i, "groupId": 1}))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        big.truncate(big.len() - 3);
        std::fs::write(root.join("bonds.json"), &big).unwrap();
        assert!(engine
            .ingest_master_data(root.to_str().unwrap(), "jp")
            .await
            .is_err());
        assert_eq!(count("jp").await, (1, 1));

        // An empty array leaves existing rows in place (no DELETE is issued).
        std::fs::write(root.join("bonds.json"), "[]").unwrap();
        engine
            .ingest_master_data(root.to_str().unwrap(), "jp")
            .await
            .unwrap();
        assert_eq!(count("jp").await, (1, 1));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn loads_schema_resolves_tables_and_skips_non_ingestable_files() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let engine = IngestionEngine::new(db).await.unwrap().with_concurrency(0);
        assert_eq!(engine.concurrency, 1);
        assert!(engine.resolve_table_name("cards").is_some());
        assert!(engine.resolve_table_name("card").is_some());
        assert!(engine.resolve_table_name("definitely_unknown").is_none());
        assert!(engine
            .ingest_master_data("/definitely/missing/master", "jp")
            .await
            .is_ok());

        let root = std::env::temp_dir().join(format!("haruki_ingest_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("unknown.json"), "[]").unwrap();
        std::fs::write(root.join("ignored.txt"), "[]").unwrap();
        assert!(engine
            .ingest_master_data(root.to_str().unwrap(), "jp")
            .await
            .is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn resolves_master_table_gap_files_and_their_unique_keys() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let engine = IngestionEngine::new(db).await.unwrap();
        for (file, table) in [
            ("characterMissionV2s", "charactermissionv2s"),
            ("bondsHonorWords", "bondshonorwords"),
            (
                "worldBloomChapterRankingRewardRanges",
                "worldbloomchapterrankingrewardranges",
            ),
            ("resourceBoxDetails", "resourceboxdetails"),
            ("materials", "materials"),
            ("practiceTickets", "practicetickets"),
            ("skillPracticeTickets", "skillpracticetickets"),
            ("characterMissionV2ExJsons", "charactermissionv2exjsons"),
            ("characterMissionV2AreaItems", "charactermissionv2areaitems"),
        ] {
            assert_eq!(
                engine.resolve_table_name(file).as_deref(),
                Some(table),
                "{file}"
            );
        }
        // Dict-of-columns layout the row parser cannot read: must stay unmapped.
        assert!(engine
            .resolve_table_name("compactResourceBoxDetails")
            .is_none());

        let default_key = vec![vec!["id".to_string(), "server_region".to_string()]];
        for table in [
            "charactermissionv2s",
            "bondshonorwords",
            "worldbloomchapterrankingrewardranges",
            "materials",
            "practicetickets",
            "skillpracticetickets",
            "charactermissionv2exjsons",
            "charactermissionv2areaitems",
        ] {
            let (columns, keys) = &engine.schema.schema_map[table];
            assert!(columns.contains_key("game_id"), "{table}");
            assert_eq!(keys, &default_key, "{table}");
        }
        // Nuverse resourceBoxDetails rows have no id/seq, so no unique key is declared.
        let (columns, keys) = &engine.schema.schema_map["resourceboxdetails"];
        assert!(!columns.contains_key("game_id"));
        assert!(keys.is_empty());
    }

    #[tokio::test]
    async fn ingests_master_table_gap_fixtures_across_region_shapes() {
        use sea_orm::Statement;
        let mut opt = ConnectOptions::new("sqlite::memory:".to_string());
        opt.max_connections(1);
        let db = Database::connect(opt).await.unwrap();
        db.execute_unprepared(
            "CREATE TABLE resourceboxdetails (resource_box_id INTEGER, resource_quantity INTEGER, \
             resource_id INTEGER, resource_box_purpose TEXT, resource_level INTEGER, \
             resource_type TEXT, server_region TEXT)",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            "CREATE TABLE charactermissionv2s (game_id INTEGER, character_mission_type TEXT, \
             character_id INTEGER, parameter_group_id INTEGER, sentence TEXT, \
             progress_sentence TEXT, is_achievement_mission INTEGER, server_region TEXT)",
        )
        .await
        .unwrap();
        let engine = IngestionEngine::new(db.clone()).await.unwrap();
        let root = std::env::temp_dir().join(format!("haruki_ingest_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();

        // CN shape: flat rows without id/seq, nullable resourceId/resourceLevel.
        std::fs::write(
            root.join("resourceBoxDetails.json"),
            r#"[{"resourceBoxId":1,"resourceQuantity":1,"resourceId":1,
                 "resourceBoxPurpose":"ad_reward","resourceLevel":null,
                 "resourceType":"ad_reward_random_box"},
                {"resourceBoxId":2,"resourceQuantity":100,"resourceId":null,
                 "resourceBoxPurpose":"shop_item","resourceLevel":null,"resourceType":"jewel"}]"#,
        )
        .unwrap();
        // Dict-of-columns sibling with no schema entry: skipped before parsing, so its
        // non-array layout must not fail the run.
        std::fs::write(
            root.join("compactResourceBoxDetails.json"),
            r#"{"__ENUM__":{"resourceType":["jewel"]},"resourceBoxId":[1],"resourceType":[0]}"#,
        )
        .unwrap();
        // CP key order first, Nuverse key order second.
        std::fs::write(
            root.join("characterMissionV2s.json"),
            r#"[{"id":1,"characterMissionType":"play_live","characterId":1,"parameterGroupId":1,
                 "sentence":"s","progressSentence":"p","isAchievementMission":false},
                {"characterId":2,"characterMissionType":"waiting_room_ex","id":2,
                 "isAchievementMission":true,"parameterGroupId":3,"progressSentence":"p",
                 "sentence":"s"}]"#,
        )
        .unwrap();
        engine
            .ingest_master_data(root.to_str().unwrap(), "cn")
            .await
            .unwrap();

        let query = |sql: String| {
            let db = db.clone();
            async move {
                db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let row = query(
            "SELECT COUNT(*) AS n, SUM(resource_id IS NULL) AS null_ids, \
             SUM(resource_quantity) AS qty FROM resourceboxdetails WHERE server_region = 'cn'"
                .to_string(),
        )
        .await;
        assert_eq!(row.try_get::<i64>("", "n").unwrap(), 2);
        assert_eq!(row.try_get::<i64>("", "null_ids").unwrap(), 1);
        assert_eq!(row.try_get::<i64>("", "qty").unwrap(), 101);
        let row = query(
            "SELECT COUNT(*) AS n, SUM(is_achievement_mission) AS achievements, \
             MAX(game_id) AS max_id FROM charactermissionv2s WHERE server_region = 'cn'"
                .to_string(),
        )
        .await;
        assert_eq!(row.try_get::<i64>("", "n").unwrap(), 2);
        assert_eq!(row.try_get::<i64>("", "achievements").unwrap(), 1);
        assert_eq!(row.try_get::<i64>("", "max_id").unwrap(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn resolves_phase2_files_and_singular_y_stems_only() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let engine = IngestionEngine::new(db).await.unwrap();
        for (file, table) in [
            (
                "customProfileCharacterIconResources",
                "customprofilecharactericonresources",
            ),
            (
                "customProfileCollectionResources",
                "customprofilecollectionresources",
            ),
            ("customProfileEtcResources", "customprofileetcresources"),
            (
                "customProfileGeneralBackgroundResources",
                "customprofilegeneralbackgroundresources",
            ),
            (
                "customProfileMaterialResources",
                "customprofilematerialresources",
            ),
            (
                "customProfileMemberStandingPictureResources",
                "customprofilememberstandingpictureresources",
            ),
            (
                "customProfilePlayerInfoResources",
                "customprofileplayerinforesources",
            ),
            ("customProfileShapeResources", "customprofileshaperesources"),
            (
                "customProfileStoryBackgroundResources",
                "customprofilestorybackgroundresources",
            ),
            ("customProfileTextColors", "customprofiletextcolors"),
            ("customProfileTextFonts", "customprofiletextfonts"),
            (
                "customProfileUserInterfaceIconResources",
                "customprofileuserinterfaceiconresources",
            ),
            ("omikujis", "omikujis"),
            ("unitStoryEpisodeGroups", "unitstoryepisodegroups"),
            ("musicCategories", "musiccategories"),
            // A singular `…y` stem reaches its `…ies` table.
            ("musicCategory", "musiccategories"),
            ("cardRarity", "cardrarities"),
        ] {
            assert_eq!(
                engine.resolve_table_name(file).as_deref(),
                Some(table),
                "{file}"
            );
        }
        // No table exists for these, so the y->ies rule must not invent one.
        assert!(engine.resolve_table_name("streamingLiveCategory").is_none());
        assert!(engine
            .resolve_table_name("mysekaiStaminaRecovery")
            .is_none());
        // Single-object master: adding a `mysekaicolorfulpasses` table would bind it
        // through the `+es` rule and fail the file, so it must stay unmapped.
        assert!(engine.resolve_table_name("mysekaiColorfulPass").is_none());
        assert!(engine.resolve_table_name("compactCostume3ds").is_none());
        let default_key = vec![vec!["id".to_string(), "server_region".to_string()]];
        for table in [
            "customprofiletextfonts",
            "customprofilecollectionresources",
            "omikujis",
            "unitstoryepisodegroups",
            "musiccategories",
        ] {
            let (columns, keys) = &engine.schema.schema_map[table];
            assert!(columns.contains_key("game_id"), "{table}");
            assert_eq!(keys, &default_key, "{table}");
        }
        for column in [
            "world_bloom_support_deck_character_bonuses",
            "world_bloom_support_deck_master_rank_bonuses",
            "world_bloom_support_deck_skill_level_bonuses",
        ] {
            assert_eq!(
                engine.schema.schema_map["worldbloomsupportdeckbonuses"].0[column],
                "json.RawMessage"
            );
        }
    }

    /// Every schema_info table is reached by exactly one file stem per region
    /// (from the registry manifests in `testdata/master_file_stems.json`), and no
    /// unmapped stem is pulled onto an unrelated table by the plural rules.
    #[tokio::test]
    async fn every_schema_table_resolves_from_exactly_one_real_file_stem() {
        #[derive(serde::Deserialize)]
        struct Fixture {
            files: std::collections::BTreeMap<String, String>,
        }
        let fixture: Fixture =
            serde_json::from_str(include_str!("testdata/master_file_stems.json")).unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let engine = IngestionEngine::new(db).await.unwrap();
        // Tables whose file is absent from some regions.
        let partial: HashMap<&str, &[&str]> = HashMap::from([
            ("custommusicscoretags", &["jp"][..]),
            ("customprofilecharactericonresources", &["jp"][..]),
            ("customprofilematerialresources", &["jp"][..]),
            ("customprofileuserinterfaceiconresources", &["jp"][..]),
            ("musiccategories", &["jp"][..]),
            ("resourceboxdetails", &["tw", "kr", "cn"][..]),
            // JP 7.0.0 tables; the other regions are still on 6.x clients.
            ("honorbackgrounds", &["jp"][..]),
            ("honorwords", &["jp"][..]),
            ("mysekaiblueprinttermmysekaimaterialcosts", &["jp"][..]),
            ("mysekaishopcosts", &["jp"][..]),
            ("mysekaishops", &["jp"][..]),
            ("mysekaisitebulkharvests", &["jp"][..]),
            ("mysekaisitebulkharvesttargetgroups", &["jp"][..]),
            ("mysekaisitebulkharvesttargets", &["jp"][..]),
            // Combination player frames (JP 6.8+); Nuverse 6.4 and EN 6.0 have none.
            ("playerframeparts", &["jp"][..]),
        ]);
        for region in crate::config::ServerRegion::ALL.map(|region| region.as_str()) {
            let mut resolved: HashMap<String, Vec<&str>> = HashMap::new();
            for (stem, regions) in &fixture.files {
                if !regions.split(',').any(|r| r == region) {
                    continue;
                }
                assert!(
                    !stem.starts_with("compact") || engine.resolve_table_name(stem).is_none(),
                    "{region}/{stem} is a dict-of-columns file and must stay unmapped"
                );
                if let Some(table) = engine.resolve_table_name(stem) {
                    resolved.entry(table).or_default().push(stem);
                }
            }
            for (table, stems) in &resolved {
                assert_eq!(stems.len(), 1, "{region}: {table} <- {stems:?}");
                let expected_stem = table.replace('_', "");
                assert_eq!(
                    stems[0].to_lowercase().replace('_', ""),
                    expected_stem,
                    "{region}: {table} resolved from an unexpected stem"
                );
            }
            for table in engine.schema.schema_map.keys() {
                let expected = partial
                    .get(table.as_str())
                    .is_none_or(|regions| regions.contains(&region));
                assert_eq!(
                    resolved.contains_key(table),
                    expected,
                    "{region}: {table} presence"
                );
            }
        }
    }

    /// The stem resolution before the plural rule moved to `sekai_schema`
    /// (verbatim, as the oracle): the shared rule gives the same table for
    /// every real stem of every region, every table name, every singular a
    /// table registers, and their underscore/case variants.
    #[test]
    fn shared_plural_rule_resolves_every_current_stem_as_before() {
        struct Oracle(HashMap<String, String>);
        impl Oracle {
            #[allow(clippy::manual_strip)] // verbatim
            fn new(tables: &[&str]) -> Self {
                let mut file_to_table = HashMap::new();
                for name in tables {
                    let no_underscores = name.replace("_", "");
                    file_to_table.insert(no_underscores.clone(), name.to_string());
                    if name.ends_with('s') {
                        file_to_table
                            .insert(name[..name.len() - 1].replace("_", ""), name.to_string());
                    }
                }
                Self(file_to_table)
            }
            fn resolve(&self, file_name_without_ext: &str) -> Option<String> {
                let normalized = file_name_without_ext.to_lowercase().replace("_", "");
                if let Some(tbl) = self.0.get(&normalized) {
                    return Some(tbl.clone());
                }
                let mut with_s = normalized.clone();
                with_s.push('s');
                if let Some(tbl) = self.0.get(&with_s) {
                    return Some(tbl.clone());
                }
                let mut with_es = normalized.clone();
                with_es.push_str("es");
                if let Some(tbl) = self.0.get(&with_es) {
                    return Some(tbl.clone());
                }
                if let Some(stem) = normalized.strip_suffix('y') {
                    if let Some(tbl) = self.0.get(&format!("{stem}ies")) {
                        return Some(tbl.clone());
                    }
                }
                None
            }
        }
        #[derive(serde::Deserialize)]
        struct Fixture {
            files: std::collections::BTreeMap<String, String>,
        }
        let fixture: Fixture =
            serde_json::from_str(include_str!("testdata/master_file_stems.json")).unwrap();
        let schema =
            MasterSchema::parse(&std::fs::read_to_string("schema_info.json").unwrap()).unwrap();
        let tables: Vec<&str> = schema.table_names().collect();
        let oracle = Oracle::new(&tables);
        let mut stems: Vec<String> = fixture.files.keys().cloned().collect();
        for table in &tables {
            stems.push(table.to_string());
            stems.extend(table.strip_suffix('s').map(str::to_string));
            stems.extend(table.strip_suffix("ies").map(|s| format!("{s}y")));
            stems.extend(table.strip_suffix("es").map(str::to_string));
        }
        stems.extend(
            [
                "streamingLiveCategory",
                "mysekaiStaminaRecovery",
                "mysekaiColorfulPass",
                "compactCostume3ds",
                "characterProfiles",
                "",
                "s",
                "y",
            ]
            .map(str::to_string),
        );
        let variants: Vec<String> = stems
            .iter()
            .flat_map(|s| {
                [
                    s.clone(),
                    s.to_uppercase(),
                    format!("_{s}"),
                    s.replace('s', "s_"),
                ]
            })
            .collect();
        let mut mapped = 0;
        for stem in &variants {
            let expected = oracle.resolve(stem);
            mapped += usize::from(expected.is_some());
            assert_eq!(schema.resolve_table_name(stem), expected, "{stem:?}");
        }
        assert!(mapped > tables.len(), "only {mapped} stems mapped");
    }

    #[tokio::test]
    async fn ingests_new_columns_and_phase2_tables_across_region_shapes() {
        use sea_orm::Statement;
        let mut opt = ConnectOptions::new("sqlite::memory:".to_string());
        opt.max_connections(1);
        let db = Database::connect(opt).await.unwrap();
        for ddl in [
            "CREATE TABLE playerframegroups (game_id INTEGER, seq INTEGER, name TEXT, \
             assetbundle_name TEXT, player_frame_type TEXT, edit_count INTEGER, \
             server_region TEXT)",
            "CREATE TABLE worldbloomsupportdeckbonuses (card_rarity_type TEXT, \
             world_bloom_support_deck_character_bonuses TEXT, \
             world_bloom_support_deck_master_rank_bonuses TEXT, \
             world_bloom_support_deck_skill_level_bonuses TEXT, server_region TEXT)",
            "CREATE TABLE customprofiletextfonts (game_id INTEGER, name TEXT, font_name TEXT, \
             assetbundle_name TEXT, server_region TEXT)",
            "CREATE TABLE musiccategories (game_id INTEGER, music_id INTEGER, \
             music_category_name TEXT, music_asset_variant_id INTEGER, published_at INTEGER, \
             server_region TEXT)",
        ] {
            db.execute_unprepared(ddl).await.unwrap();
        }
        let engine = IngestionEngine::new(db.clone()).await.unwrap();
        let root = std::env::temp_dir().join(format!("haruki_ingest_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        // JP row carries the new keys, the second (Nuverse-shaped) row does not.
        std::fs::write(
            root.join("playerFrameGroups.json"),
            r#"[{"id":1,"seq":1,"name":"a","assetbundleName":"x","playerFrameType":"single","editCount":0},
                {"assetbundleName":"y","id":2,"name":"b","seq":2}]"#,
        )
        .unwrap();
        std::fs::write(
            root.join("worldBloomSupportDeckBonuses.json"),
            r#"[{"cardRarityType":"rarity_1",
                 "worldBloomSupportDeckCharacterBonuses":[{"bonusRate":5.5,"id":10101,
                   "worldBloomSupportDeckCharacterType":"specific"}],
                 "worldBloomSupportDeckMasterRankBonuses":[{"bonusRate":0.0,"id":10101,"masterRank":0}],
                 "worldBloomSupportDeckSkillLevelBonuses":[]}]"#,
        )
        .unwrap();
        std::fs::write(
            root.join("customProfileTextFonts.json"),
            r#"[{"id":1,"name":"ピュア１","fontName":"FOT-RodinNTLGPro-DB","assetbundleName":"custom_profile/font"},
                {"fontName":"NotoSansCJKtc-Medium","id":2,"name":"純真1"}]"#,
        )
        .unwrap();
        std::fs::write(
            root.join("musicCategories.json"),
            r#"[{"id":1,"musicId":1,"musicCategoryName":"mv"},
                {"id":2,"musicId":1,"musicCategoryName":"original","musicAssetVariantId":47701,
                 "publishedAt":1788404400000}]"#,
        )
        .unwrap();
        // Single-object sibling without a table: skipped, must not fail the run.
        std::fs::write(
            root.join("mysekaiColorfulPass.json"),
            r#"{"id":1,"expireDays":30}"#,
        )
        .unwrap();
        engine
            .ingest_master_data(root.to_str().unwrap(), "jp")
            .await
            .unwrap();

        let query = |sql: &'static str| {
            let db = db.clone();
            async move {
                db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let row = query(
            "SELECT COUNT(*) AS n, SUM(player_frame_type IS NULL) AS null_types, \
             MIN(edit_count) AS min_edit FROM playerframegroups WHERE server_region = 'jp'",
        )
        .await;
        assert_eq!(row.try_get::<i64>("", "n").unwrap(), 2);
        assert_eq!(row.try_get::<i64>("", "null_types").unwrap(), 1);
        assert_eq!(row.try_get::<i64>("", "min_edit").unwrap(), 0);
        let row = query(
            "SELECT world_bloom_support_deck_character_bonuses AS c, \
             world_bloom_support_deck_skill_level_bonuses AS s \
             FROM worldbloomsupportdeckbonuses WHERE server_region = 'jp'",
        )
        .await;
        let character: Value =
            serde_json::from_str(&row.try_get::<String>("", "c").unwrap()).unwrap();
        assert_eq!(character[0]["bonusRate"], json!(5.5));
        assert_eq!(row.try_get::<String>("", "s").unwrap(), "[]");
        let row = query(
            "SELECT COUNT(*) AS n, SUM(assetbundle_name IS NULL) AS null_ab \
             FROM customprofiletextfonts WHERE server_region = 'jp'",
        )
        .await;
        assert_eq!(row.try_get::<i64>("", "n").unwrap(), 2);
        assert_eq!(row.try_get::<i64>("", "null_ab").unwrap(), 1);
        let row = query(
            "SELECT COUNT(*) AS n, MAX(music_asset_variant_id) AS variant, \
             MAX(published_at) AS published FROM musiccategories WHERE server_region = 'jp'",
        )
        .await;
        assert_eq!(row.try_get::<i64>("", "n").unwrap(), 2);
        assert_eq!(row.try_get::<i64>("", "variant").unwrap(), 47701);
        assert_eq!(
            row.try_get::<i64>("", "published").unwrap(),
            1_788_404_400_000
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn ingests_birthday_parties_and_total_rewards_per_region() {
        use sea_orm::Statement;
        let mut opt = ConnectOptions::new("sqlite::memory:".to_string());
        opt.max_connections(1);
        let db = Database::connect(opt).await.unwrap();
        let schema =
            MasterSchema::parse(&std::fs::read_to_string("schema_info.json").unwrap()).unwrap();
        let files = [
            (
                "birthdayParties",
                include_str!("testdata/ingest_fixture/birthdayParties.json"),
            ),
            (
                "birthdayPartyDeliveryTotalRewards",
                include_str!("testdata/ingest_fixture/birthdayPartyDeliveryTotalRewards.json"),
            ),
        ];
        let root = std::env::temp_dir().join(format!("haruki_birthday_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        for (stem, body) in files {
            let table = schema.resolve_table_name(stem).unwrap();
            let (cols, _) = schema.table(&table).unwrap();
            let columns = cols.keys().cloned().collect::<Vec<_>>().join(", ");
            db.execute_unprepared(&format!("CREATE TABLE {table} ({columns})"))
                .await
                .unwrap();
            std::fs::write(root.join(format!("{stem}.json")), body).unwrap();
        }
        assert_eq!(
            schema.resolve_table_name("birthdayParties").as_deref(),
            Some("birthdayparties")
        );
        let engine = IngestionEngine::new(db.clone()).await.unwrap();
        for region in ["cn", "jp", "jp"] {
            engine
                .ingest_master_data(root.to_str().unwrap(), region)
                .await
                .unwrap();
        }
        let row = db.query_one_raw(Statement::from_string(db.get_database_backend(),
            "SELECT COUNT(*) AS n, MIN(game_character_unit_id) AS unit, MIN(start_at) AS start_at, MIN(closed_at) AS closed_at FROM birthdayparties WHERE game_id = 1"
        )).await.unwrap().unwrap();
        assert_eq!(row.try_get::<i64>("", "n").unwrap(), 2);
        assert_eq!(row.try_get::<i64>("", "unit").unwrap(), 6);
        assert_eq!(
            row.try_get::<i64>("", "start_at").unwrap(),
            1_759_330_800_000
        );
        assert_eq!(
            row.try_get::<i64>("", "closed_at").unwrap(),
            1_759_849_199_000
        );
        let row = db.query_one_raw(Statement::from_string(db.get_database_backend(),
            "SELECT COUNT(*) AS n, MAX(requirement) AS cap FROM birthdaypartydeliverytotalrewards WHERE server_region = 'jp' AND birthday_party_id = 1"
        )).await.unwrap().unwrap();
        assert_eq!(row.try_get::<i64>("", "n").unwrap(), 5);
        assert_eq!(row.try_get::<i64>("", "cap").unwrap(), 400);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn ingests_mysekai_followups_without_losing_region_or_optional_data() {
        use sea_orm::Statement;
        let mut opt = ConnectOptions::new("sqlite::memory:".to_string());
        opt.max_connections(1);
        let db = Database::connect(opt).await.unwrap();
        let schema =
            MasterSchema::parse(&std::fs::read_to_string("schema_info.json").unwrap()).unwrap();
        let files = [
            (
                "mysekaiBlueprintShops",
                include_str!("testdata/ingest_fixture/mysekaiBlueprintShops.json"),
            ),
            (
                "mysekaiMaterialPossessions",
                include_str!("testdata/ingest_fixture/mysekaiMaterialPossessions.json"),
            ),
            (
                "mysekaiRankObtainedExps",
                include_str!("testdata/ingest_fixture/mysekaiRankObtainedExps.json"),
            ),
            (
                "mysekaiTools",
                include_str!("testdata/ingest_fixture/mysekaiTools.json"),
            ),
            (
                "mysekaiSites",
                include_str!("testdata/ingest_fixture/mysekaiSites.json"),
            ),
            (
                "mysekaiCharacterTalkPreActions",
                include_str!("testdata/ingest_fixture/mysekaiCharacterTalkPreActions.json"),
            ),
        ];
        let root = std::env::temp_dir().join(format!("haruki_mysekai_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        for (stem, body) in files {
            let table = schema.resolve_table_name(stem).unwrap();
            let (cols, _) = schema.table(&table).unwrap();
            let columns = cols.keys().cloned().collect::<Vec<_>>().join(", ");
            db.execute_unprepared(&format!("CREATE TABLE {table} ({columns})"))
                .await
                .unwrap();
            std::fs::write(root.join(format!("{stem}.json")), body).unwrap();
        }
        let engine = IngestionEngine::new(db.clone()).await.unwrap();
        // Identical IDs in different regions must coexist; re-ingest replaces only its region.
        for region in ["en", "jp", "jp"] {
            engine
                .ingest_master_data(root.to_str().unwrap(), region)
                .await
                .unwrap();
        }
        let shops = db.query_all_raw(Statement::from_string(db.get_database_backend(),
            "SELECT server_region, mysekai_blueprint_shop_item_lottery_type AS kind, consume_jewel_quantity AS cost, purchase_limit FROM mysekaiblueprintshops ORDER BY server_region, kind"
        )).await.unwrap();
        assert_eq!(shops.len(), 4);
        for (row, kind, limit) in [
            (&shops[0], "daily", 5),
            (&shops[1], "weekly", 3),
            (&shops[2], "daily", 5),
            (&shops[3], "weekly", 3),
        ] {
            assert_eq!(row.try_get::<String>("", "kind").unwrap(), kind);
            assert_eq!(row.try_get::<i64>("", "cost").unwrap(), 100);
            assert_eq!(row.try_get::<i64>("", "purchase_limit").unwrap(), limit);
        }
        let row = db.query_one_raw(Statement::from_string(db.get_database_backend(),
            "SELECT COUNT(*) AS n, MAX(possession_limit) AS cap FROM mysekaimaterialpossessions WHERE server_region = 'jp'"
        )).await.unwrap().unwrap();
        assert_eq!(row.try_get::<i64>("", "n").unwrap(), 11);
        assert_eq!(row.try_get::<i64>("", "cap").unwrap(), 99999);
        let exps = db.query_all_raw(Statement::from_string(db.get_database_backend(),
            "SELECT server_region, game_id, mysekai_rank_obtained_exp_type AS kind, quantity FROM mysekairankobtainedexps ORDER BY server_region"
        )).await.unwrap();
        assert_eq!(exps.len(), 2);
        for (row, region) in [(&exps[0], "en"), (&exps[1], "jp")] {
            assert_eq!(row.try_get::<String>("", "server_region").unwrap(), region);
            assert_eq!(row.try_get::<i64>("", "game_id").unwrap(), 1);
            assert_eq!(
                row.try_get::<String>("", "kind").unwrap(),
                "craft_mysekai_fixture_first_bonus"
            );
            assert_eq!(row.try_get::<i64>("", "quantity").unwrap(), 1000);
        }
        let row = db.query_one_raw(Statement::from_string(db.get_database_backend(),
            "SELECT COUNT(*) AS n, MIN(cool_time_micro_seconds) AS cool, MIN(assetbundle_name) AS bundle FROM mysekaitools WHERE game_id = 5"
        )).await.unwrap().unwrap();
        assert_eq!(row.try_get::<i64>("", "n").unwrap(), 2);
        assert_eq!(row.try_get::<f64>("", "cool").unwrap(), 500.0);
        assert_eq!(row.try_get::<String>("", "bundle").unwrap(), "pickax0005");
        let row = db.query_one_raw(Statement::from_string(db.get_database_backend(),
            "SELECT is_enabled_for_multi, preset_group_id FROM mysekaisites WHERE game_id = 5 AND server_region = 'jp'"
        )).await.unwrap().unwrap();
        assert!(!row.try_get::<bool>("", "is_enabled_for_multi").unwrap());
        assert_eq!(
            row.try_get::<Option<i64>>("", "preset_group_id").unwrap(),
            None
        );
        std::fs::write(
            root.join("mysekaiCharacterTalkPreActions.json"),
            r#"[{"id":1,"mysekaiCharacterTalkFreeTimelineGroupId":42}]"#,
        )
        .unwrap();
        engine
            .ingest_master_data(root.to_str().unwrap(), "jp")
            .await
            .unwrap();
        let rows = db.query_all_raw(Statement::from_string(db.get_database_backend(),
            "SELECT server_region, mysekai_character_talk_free_timeline_group_id AS timeline FROM mysekaicharactertalkpreactions ORDER BY server_region"
        )).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].try_get::<String>("", "server_region").unwrap(),
            "en"
        );
        assert_eq!(
            rows[0].try_get::<Option<i64>>("", "timeline").unwrap(),
            None
        );
        assert_eq!(
            rows[1].try_get::<Option<i64>>("", "timeline").unwrap(),
            Some(42)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn ingests_jp_700_tables_columns_and_virtual_items() {
        use sea_orm::Statement;
        let mut opt = ConnectOptions::new("sqlite::memory:".to_string());
        opt.max_connections(1);
        let db = Database::connect(opt).await.unwrap();
        let schema =
            MasterSchema::parse(&std::fs::read_to_string("schema_info.json").unwrap()).unwrap();
        for table in [
            "areas",
            "areaitemlevels",
            "honorbackgrounds",
            "mysekaigates",
            "virtualitems",
            "virtuallives",
        ] {
            let (cols, _) = schema.table(table).unwrap();
            let mut names: Vec<&String> = cols.keys().collect();
            names.sort();
            let cols = names
                .iter()
                .map(|c| c.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            db.execute_unprepared(&format!("CREATE TABLE {table} ({cols})"))
                .await
                .unwrap();
        }
        let engine = IngestionEngine::new(db.clone()).await.unwrap();
        let root = std::env::temp_dir().join(format!("haruki_ingest_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        // Trimmed JP 7.0.0.13 rows.
        let files = [
            (
                "areas.json",
                r#"[{"id":1,"assetbundleName":"area1","name":"a"},
                    {"id":27,"assetbundleName":"area27","name":"？？？のセカイ","name2":"大樹のセカイ",
                     "evolveReleaseConditionId1":121702,"evolveReleaseConditionId2":121703}]"#,
            ),
            (
                "areaItemLevels.json",
                r#"[{"areaItemId":56,"level":1,"targetUnit":"any","targetCardAttr":"any",
                     "power1BonusRate":0.5,"sentence":"a"},
                    {"areaItemId":56,"level":1,"targetUnit":"multi_unit","targetCardAttr":"any",
                     "power1BonusRate":0.5,"sentence":"b"}]"#,
            ),
            (
                "honorBackgrounds.json",
                r#"[{"id":10101,"seq":1,"honorGroupId":1,"assetbundleName":"honor_bg_style_01_01",
                     "name":"n","description":"d"}]"#,
            ),
            (
                "mysekaiGates.json",
                r#"[{"id":1,"unit":"light_sound","mysekaiGateType":"unit"},
                    {"id":6,"unit":"none","mysekaiGateType":"shuffle"}]"#,
            ),
            (
                "virtualItems.json",
                r#"[{"id":9,"virtualItemCategory":"spread","virtualItemType":"permanent",
                     "costVirtualCoin":300,"unit":"idol"}]"#,
            ),
            (
                "virtualLives.json",
                r#"[{"id":491,"virtualLiveType":"solo_virtual_live","virtualLiveGroupId":2,
                     "virtualLiveTotalCheerPointRewards":[{"id":1,"virtualLiveId":491,
                       "threshold":300,"resourceBoxId":101001}],
                     "virtualLiveTotalCheerPointSurplusReward":{"id":1,"virtualLiveId":491,
                       "basePoint":10,"resourceBoxId":1},
                     "virtualLiveVirtualItemOverrideCost":{"id":1,"virtualLiveId":491,
                       "costResourceType":"material","costResourceId":282}}]"#,
            ),
        ];
        for (name, body) in files {
            std::fs::write(root.join(name), body).unwrap();
        }
        engine
            .ingest_master_data(root.to_str().unwrap(), "jp")
            .await
            .unwrap();

        let query = |sql: &'static str| {
            let db = db.clone();
            async move {
                db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let row = query(
            "SELECT COUNT(*) AS n, MAX(name2) AS name2, MAX(evolve_release_condition_id2) AS ev \
             FROM areas WHERE server_region = 'jp'",
        )
        .await;
        assert_eq!(row.try_get::<i64>("", "n").unwrap(), 2);
        assert_eq!(row.try_get::<String>("", "name2").unwrap(), "大樹のセカイ");
        assert_eq!(row.try_get::<i64>("", "ev").unwrap(), 121703);
        let row = query(
            "SELECT COUNT(*) AS n, SUM(target_unit = 'multi_unit') AS multi \
             FROM areaitemlevels WHERE server_region = 'jp' AND area_item_id = 56",
        )
        .await;
        assert_eq!(row.try_get::<i64>("", "n").unwrap(), 2);
        assert_eq!(row.try_get::<i64>("", "multi").unwrap(), 1);
        let row =
            query("SELECT honor_group_id AS g FROM honorbackgrounds WHERE game_id = 10101").await;
        assert_eq!(row.try_get::<i64>("", "g").unwrap(), 1);
        let row = query("SELECT mysekai_gate_type AS t FROM mysekaigates WHERE game_id = 6").await;
        assert_eq!(row.try_get::<String>("", "t").unwrap(), "shuffle");
        // No longer skipped as a legacy table.
        let row = query(
            "SELECT virtual_item_type AS t, cost_virtual_coin AS c FROM virtualitems \
             WHERE game_id = 9 AND server_region = 'jp'",
        )
        .await;
        assert_eq!(row.try_get::<String>("", "t").unwrap(), "permanent");
        assert_eq!(row.try_get::<i64>("", "c").unwrap(), 300);
        let row = query(
            "SELECT virtual_live_total_cheer_point_rewards AS r, \
             virtual_live_total_cheer_point_surplus_reward AS s, \
             virtual_live_virtual_item_override_cost AS o FROM virtuallives WHERE game_id = 491",
        )
        .await;
        let rewards: Value =
            serde_json::from_str(&row.try_get::<String>("", "r").unwrap()).unwrap();
        assert_eq!(rewards[0]["threshold"], json!(300));
        let surplus: Value =
            serde_json::from_str(&row.try_get::<String>("", "s").unwrap()).unwrap();
        assert_eq!(surplus["basePoint"], json!(10));
        let cost: Value = serde_json::from_str(&row.try_get::<String>("", "o").unwrap()).unwrap();
        assert_eq!(cost["costResourceId"], json!(282));
        std::fs::remove_dir_all(root).unwrap();
    }
}
