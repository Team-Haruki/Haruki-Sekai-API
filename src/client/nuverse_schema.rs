use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::error::AppError;

#[derive(Debug, Clone, Deserialize)]
pub struct NuverseSchemaBundle {
    #[serde(default)]
    schemas: Vec<JsonValue>,
    #[serde(default)]
    master: HashMap<String, String>,
    #[serde(default)]
    api: Vec<ApiSchemaMapping>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiSchemaMapping {
    path: String,
    #[serde(default)]
    schema: Option<String>,
    #[serde(default)]
    fields: Vec<ApiFieldMapping>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiFieldMapping {
    selector: String,
    schema: String,
}

#[derive(Debug, Clone)]
pub struct NuverseSchemaStore {
    registry: Arc<Registry>,
    master: HashMap<String, String>,
    api: Vec<ApiSchemaMapping>,
    /// Names the bundle refers to (field types, master map, API mappings)
    /// that no schema in it defines, sorted. A value typed by one is kept
    /// unrestored.
    unresolved: Vec<String>,
}

type Registry = HashMap<String, Arc<Schema>>;

#[derive(Debug, Clone)]
struct Schema {
    kind: SchemaKind,
    name: Option<String>,
    fields: Vec<Field>,
    items: Option<Arc<Schema>>,
    values: Option<Arc<Schema>>,
    union_of: Vec<Arc<Schema>>,
    union_dispatch: Vec<UnionVariant>,
    /// For records: array position -> index into `fields` for int-`msgpack_key`
    /// fields, sized to `max int key + 1`. Precomputed at parse time so the
    /// array-restore hot path needs no per-record map allocation. Empty otherwise.
    int_field_index: Vec<Option<usize>>,
    /// For records: msgpack key (string form) -> index into `fields`. Precomputed
    /// at parse time so the object-restore path is a single by-value pass over
    /// the source map instead of per-field lookups plus a leftover scan.
    str_field_index: HashMap<String, usize>,
}

#[derive(Debug, Clone)]
enum SchemaKind {
    Null,
    Boolean,
    Int,
    Long,
    Float,
    Double,
    Bytes,
    String,
    Record,
    Array,
    Map,
    Union,
    Ref,
    Any,
}

#[derive(Debug, Clone)]
struct Field {
    name: String,
    ty: Arc<Schema>,
    key: MsgpackKey,
}

#[derive(Debug, Clone)]
enum MsgpackKey {
    String(String),
    Int(i64),
}

#[derive(Debug, Clone)]
struct UnionVariant {
    key: i64,
    ty: String,
}

impl NuverseSchemaStore {
    pub fn from_slice(data: &[u8]) -> Result<Self, AppError> {
        let bundle: NuverseSchemaBundle = serde_json::from_slice(data)
            .map_err(|e| AppError::ParseError(format!("Nuverse schema bundle: {}", e)))?;
        Self::from_bundle(bundle)
    }

    pub fn from_bundle(bundle: NuverseSchemaBundle) -> Result<Self, AppError> {
        let mut builder = SchemaBuilder::default();
        for schema in &bundle.schemas {
            builder.parse_root(schema)?;
        }
        let (registry, mut refs) = builder.finish();
        refs.extend(bundle.master.values().cloned());
        for mapping in &bundle.api {
            refs.extend(mapping.schema.iter().cloned());
            refs.extend(mapping.fields.iter().map(|field| field.schema.clone()));
        }
        let unresolved = refs
            .into_iter()
            .filter(|name| !registry.contains_key(name))
            .collect();
        Ok(Self {
            registry: Arc::new(registry),
            master: bundle.master,
            api: bundle.api,
            unresolved,
        })
    }

    /// The names the bundle refers to (field types, master map entries, API
    /// mappings) that no schema in it defines, sorted and deduplicated. A
    /// value typed by one passes through unrestored, so a non-empty list is
    /// a defect of the bundle's generator (a nested type's ref, for one),
    /// reported when the bundle is loaded.
    pub fn unresolved_refs(&self) -> &[String] {
        &self.unresolved
    }

    pub fn restore_master_msgpack(
        &self,
        msgpack: &[u8],
    ) -> Result<IndexMap<String, JsonValue>, AppError> {
        let raw = sekai_crypto::decode_msgpack_value(msgpack)?;
        let JsonValue::Object(raw_obj) = raw else {
            return Err(AppError::ParseError(
                "Nuverse master payload must be an object".to_string(),
            ));
        };
        let mut restored = IndexMap::with_capacity(raw_obj.len());
        let mut expanded = Vec::new();
        for (key, value) in raw_obj {
            let mut tables = self.restore_master_table(key, value)?.into_iter();
            if let Some((key, value)) = tables.next() {
                restored.insert(key, value);
            }
            expanded.extend(tables);
        }
        for (key, value) in expanded {
            restored.insert(key, value);
        }
        Ok(restored)
    }

    /// Restore one row of an array-shaped master table (the per-row half of
    /// [`restore_master_table`], for callers that stream rows).
    ///
    /// [`restore_master_table`]: Self::restore_master_table
    pub fn restore_master_row(&self, key: &str, row: JsonValue) -> Result<JsonValue, AppError> {
        match self.master.get(key).and_then(|name| self.schema(name)) {
            Some(schema) => restore_json(schema, row, &self.registry),
            None => {
                if row.is_array() {
                    crate::telemetry::nuverse_unmapped_master_key(key);
                }
                Ok(row)
            }
        }
    }

    /// Schema-restore one top-level master table without expanding it (the
    /// first half of [`restore_master_table`]).
    ///
    /// [`restore_master_table`]: Self::restore_master_table
    pub fn restore_master_whole(&self, key: &str, value: JsonValue) -> Result<JsonValue, AppError> {
        match self.master.get(key).and_then(|name| self.schema(name)) {
            Some(schema) => restore_master_value(schema, value, &self.registry),
            None => {
                if has_positional_rows(&value) {
                    crate::telemetry::nuverse_unmapped_master_key(key);
                }
                Ok(value)
            }
        }
    }

    /// Restore one top-level master table. Yields the (schema-restored) table
    /// itself first and, for a `compactFoo` column-oriented table, the derived
    /// row-oriented `foo` table after it. Callers that persist tables one at a
    /// time must give derived tables precedence over a raw table of the same
    /// name, which is what [`restore_master_msgpack`] does for whole payloads.
    ///
    /// This holds the expanded table in memory next to the compact one;
    /// writers should stream it with [`compact_derived_rows`] instead.
    ///
    /// [`restore_master_msgpack`]: Self::restore_master_msgpack
    pub fn restore_master_table(
        &self,
        key: String,
        value: JsonValue,
    ) -> Result<Vec<(String, JsonValue)>, AppError> {
        let value = self.restore_master_whole(&key, value)?;
        let derived = compact_derived_rows(&key, &value)
            .map(|(derived_key, rows)| (derived_key, JsonValue::Array(rows.collect())));
        let mut tables = Vec::with_capacity(2);
        tables.push((key, value));
        tables.extend(derived);
        Ok(tables)
    }

    pub fn restore_api_json(&self, path: &str, value: JsonValue) -> Result<JsonValue, AppError> {
        let Some(mapping) = self.api_mapping_for_path(path) else {
            return Ok(value);
        };
        let mut restored = match mapping
            .schema
            .as_ref()
            .and_then(|schema_name| self.schema(schema_name))
        {
            Some(schema) => restore_json(schema, value, &self.registry)?,
            None => value,
        };
        for field in &mapping.fields {
            if let Some(schema) = self.schema(&field.schema) {
                restore_selector(&mut restored, &field.selector, schema, &self.registry)?;
            }
        }
        Ok(restored)
    }

    fn api_mapping_for_path(&self, path: &str) -> Option<&ApiSchemaMapping> {
        self.api
            .iter()
            .filter(|mapping| path_matches(&mapping.path, path))
            .max_by_key(|mapping| mapping.path.len())
    }

    fn schema(&self, name: &str) -> Option<&Arc<Schema>> {
        self.registry.get(name)
    }
}

/// For a column-oriented `compactFoo` table, the name of the row-oriented
/// table derived from it (`foo`) and that table's rows, built one at a time.
/// A large compact table expands to several times its own size, so a writer
/// that takes the rows from here never holds the expanded table.
pub fn compact_derived_rows<'a>(
    key: &str,
    value: &'a JsonValue,
) -> Option<(String, impl Iterator<Item = JsonValue> + 'a)> {
    let suffix = key.strip_prefix("compact")?;
    let first = suffix.chars().next()?;
    let table = value.as_object()?;
    let mut derived_key = first.to_lowercase().collect::<String>();
    derived_key.push_str(&suffix[first.len_utf8()..]);
    Some((derived_key, compact_master_rows(table)))
}

fn compact_master_rows(data: &JsonMap<String, JsonValue>) -> impl Iterator<Item = JsonValue> + '_ {
    let enums = data.get("__ENUM__").and_then(JsonValue::as_object);
    // Each column with the enum dictionary its values index into, if any.
    let columns = data
        .iter()
        .filter_map(|(key, value)| {
            if key == "__ENUM__" {
                return None;
            }
            let dictionary = enums
                .and_then(|enums| enums.get(key))
                .and_then(JsonValue::as_array);
            value.as_array().map(|values| (key, values, dictionary))
        })
        .collect::<Vec<_>>();
    let row_count = columns
        .iter()
        .map(|(_, values, _)| values.len())
        .min()
        .unwrap_or(0);
    (0..row_count).map(move |index| {
        let row = columns
            .iter()
            .map(|(key, values, dictionary)| {
                let cell = &values[index];
                let value = match dictionary {
                    Some(_) if cell.is_null() => JsonValue::Null,
                    Some(dictionary) => match cell.as_u64() {
                        Some(value) => dictionary
                            .get(value as usize)
                            .cloned()
                            .unwrap_or(JsonValue::Null),
                        None => cell.clone(),
                    },
                    None => cell.clone(),
                };
                ((*key).clone(), value)
            })
            .collect::<JsonMap<_, _>>();
        JsonValue::Object(row)
    })
}

/// Whether an unmapped master table loses anything: rows that arrive as
/// arrays (positional, int-keyed types) need a schema to get their field
/// names. Rows that arrive as objects (types keyed by name, compact tables)
/// already carry them and pass through as they are.
fn has_positional_rows(value: &JsonValue) -> bool {
    match value {
        JsonValue::Array(rows) => rows.iter().any(JsonValue::is_array),
        _ => false,
    }
}

fn restore_master_value(
    schema: &Schema,
    value: JsonValue,
    registry: &Registry,
) -> Result<JsonValue, AppError> {
    if let JsonValue::Array(arr) = value {
        return arr
            .into_iter()
            .map(|item| restore_json(schema, item, registry))
            .collect::<Result<Vec<_>, _>>()
            .map(JsonValue::Array);
    }
    restore_json(schema, value, registry)
}

fn path_matches(pattern: &str, path: &str) -> bool {
    let path = path.split_once('?').map(|(p, _)| p).unwrap_or(path);
    let pattern = pattern.split_once('?').map(|(p, _)| p).unwrap_or(pattern);
    if pattern == path {
        return true;
    }
    let pattern_parts: Vec<_> = pattern.trim_matches('/').split('/').collect();
    let path_parts: Vec<_> = path.trim_matches('/').split('/').collect();
    if pattern_parts.len() != path_parts.len() {
        return false;
    }
    pattern_parts
        .iter()
        .zip(path_parts.iter())
        .all(|(p, v)| (p.starts_with('{') && p.ends_with('}')) || *p == *v)
}

#[derive(Default)]
struct SchemaBuilder {
    registry: Registry,
    /// Every non-primitive type name a schema referred to before it was
    /// defined (it may be defined later in the bundle).
    refs: std::collections::BTreeSet<String>,
}

impl SchemaBuilder {
    fn parse_root(&mut self, raw: &JsonValue) -> Result<Arc<Schema>, AppError> {
        if let Some(arr) = raw.as_array() {
            let mut first = None;
            for item in arr {
                let parsed = self.parse_schema(item)?;
                if first.is_none() {
                    first = Some(parsed);
                }
            }
            return first.ok_or_else(|| AppError::ParseError("empty schema array".to_string()));
        }
        self.parse_schema(raw)
    }

    fn parse_schema(&mut self, raw: &JsonValue) -> Result<Arc<Schema>, AppError> {
        match raw {
            JsonValue::String(name) => Ok(self.primitive_or_ref(name)),
            JsonValue::Array(items) => {
                let union_of = items
                    .iter()
                    .map(|item| self.parse_schema(item))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Arc::new(Schema {
                    kind: SchemaKind::Union,
                    name: None,
                    fields: Vec::new(),
                    items: None,
                    values: None,
                    union_of,
                    union_dispatch: Vec::new(),
                    int_field_index: Vec::new(),
                    str_field_index: HashMap::new(),
                }))
            }
            JsonValue::Object(obj) => self.parse_object(obj),
            _ => Ok(ANY_NODE.clone()),
        }
    }

    fn parse_object(&mut self, obj: &JsonMap<String, JsonValue>) -> Result<Arc<Schema>, AppError> {
        let Some(ty) = obj.get("type") else {
            return Ok(NULL_NODE.clone());
        };
        if ty.is_array() {
            return self.parse_schema(ty);
        }
        let ty = ty.as_str().unwrap_or("null");
        match ty {
            "record" => self.parse_record(obj),
            "array" => {
                let items = obj
                    .get("items")
                    .map(|v| self.parse_schema(v))
                    .transpose()?
                    .unwrap_or_else(|| ANY_NODE.clone());
                Ok(Arc::new(Schema {
                    kind: SchemaKind::Array,
                    name: None,
                    fields: Vec::new(),
                    items: Some(items),
                    values: None,
                    union_of: Vec::new(),
                    union_dispatch: Vec::new(),
                    int_field_index: Vec::new(),
                    str_field_index: HashMap::new(),
                }))
            }
            "map" => {
                let values = obj
                    .get("values")
                    .map(|v| self.parse_schema(v))
                    .transpose()?
                    .unwrap_or_else(|| ANY_NODE.clone());
                Ok(Arc::new(Schema {
                    kind: SchemaKind::Map,
                    name: None,
                    fields: Vec::new(),
                    items: None,
                    values: Some(values),
                    union_of: Vec::new(),
                    union_dispatch: Vec::new(),
                    int_field_index: Vec::new(),
                    str_field_index: HashMap::new(),
                }))
            }
            primitive => Ok(self.primitive_or_ref(primitive)),
        }
    }

    fn parse_record(&mut self, obj: &JsonMap<String, JsonValue>) -> Result<Arc<Schema>, AppError> {
        let short_name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let namespace = obj
            .get("namespace")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let full_name = if !namespace.is_empty() && !short_name.contains('.') {
            format!("{namespace}.{short_name}")
        } else {
            short_name.clone()
        };

        let fields = obj
            .get("fields")
            .and_then(|v| v.as_array())
            .map(|raw_fields| {
                raw_fields
                    .iter()
                    .map(|field| self.parse_field(field))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();

        let union_dispatch = parse_union_dispatch(obj);
        let int_field_index = build_int_field_index(&fields);
        let str_field_index = build_str_field_index(&fields);

        let schema = Arc::new(Schema {
            kind: SchemaKind::Record,
            name: Some(full_name.clone()),
            fields,
            items: None,
            values: None,
            union_of: Vec::new(),
            union_dispatch,
            int_field_index,
            str_field_index,
        });
        if !full_name.is_empty() {
            self.registry.insert(full_name, schema.clone());
        }
        if !short_name.is_empty() {
            self.registry.insert(short_name, schema.clone());
        }
        Ok(schema)
    }

    fn parse_field(&mut self, raw: &JsonValue) -> Result<Field, AppError> {
        let obj = raw
            .as_object()
            .ok_or_else(|| AppError::ParseError("Avro field must be an object".to_string()))?;
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AppError::ParseError("Avro field missing name".to_string()))?
            .to_string();
        let ty = obj
            .get("type")
            .map(|v| self.parse_schema(v))
            .transpose()?
            .unwrap_or_else(|| ANY_NODE.clone());
        let key = match obj.get("msgpack_key") {
            Some(JsonValue::Number(n)) => MsgpackKey::Int(n.as_i64().unwrap_or_default()),
            Some(JsonValue::String(s)) => MsgpackKey::String(s.clone()),
            _ => MsgpackKey::String(name.clone()),
        };
        Ok(Field { name, ty, key })
    }

    fn primitive_or_ref(&mut self, name: &str) -> Arc<Schema> {
        match name {
            "null" => NULL_NODE.clone(),
            "boolean" => BOOLEAN_NODE.clone(),
            "int" => INT_NODE.clone(),
            "long" => LONG_NODE.clone(),
            "float" => FLOAT_NODE.clone(),
            "double" => DOUBLE_NODE.clone(),
            "bytes" => BYTES_NODE.clone(),
            "string" => STRING_NODE.clone(),
            _ => {
                if let Some(schema) = self.registry.get(name) {
                    return schema.clone();
                }
                self.refs.insert(name.to_string());
                // An unresolved ref carries its target name, so it cannot be a
                // shared canonical node.
                Arc::new(Schema {
                    kind: SchemaKind::Ref,
                    name: Some(name.to_string()),
                    fields: Vec::new(),
                    items: None,
                    values: None,
                    union_of: Vec::new(),
                    union_dispatch: Vec::new(),
                    int_field_index: Vec::new(),
                    str_field_index: HashMap::new(),
                })
            }
        }
    }

    /// The registry, and every name referred to before its definition.
    fn finish(self) -> (Registry, std::collections::BTreeSet<String>) {
        (self.registry, self.refs)
    }
}

fn parse_union_dispatch(obj: &JsonMap<String, JsonValue>) -> Vec<UnionVariant> {
    obj.get("msgpack_unions")
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let key = item.get("key").and_then(JsonValue::as_i64)?;
            let ty = item.get("type").and_then(JsonValue::as_str)?.to_string();
            Some(UnionVariant { key, ty })
        })
        .collect()
}

fn build_int_field_index(fields: &[Field]) -> Vec<Option<usize>> {
    let Some(max) = fields.iter().filter_map(nonnegative_int_key).max() else {
        return Vec::new();
    };
    let mut index = vec![None; (max as usize) + 1];
    for (field_idx, field) in fields.iter().enumerate() {
        if let Some(key) = nonnegative_int_key(field) {
            index[key as usize] = Some(field_idx);
        }
    }
    index
}

fn nonnegative_int_key(field: &Field) -> Option<i64> {
    match field.key {
        MsgpackKey::Int(key) if key >= 0 => Some(key),
        _ => None,
    }
}

fn build_str_field_index(fields: &[Field]) -> HashMap<String, usize> {
    fields
        .iter()
        .enumerate()
        .map(|(field_idx, field)| {
            let key = match &field.key {
                MsgpackKey::String(key) => key.clone(),
                MsgpackKey::Int(idx) => idx.to_string(),
            };
            (key, field_idx)
        })
        .collect()
}

fn restore_json(
    schema: &Schema,
    value: JsonValue,
    registry: &Registry,
) -> Result<JsonValue, AppError> {
    let schema = resolve_schema(schema, registry);
    match schema.kind {
        SchemaKind::Null => Ok(JsonValue::Null),
        SchemaKind::Boolean
        | SchemaKind::Int
        | SchemaKind::Long
        | SchemaKind::Float
        | SchemaKind::Double
        | SchemaKind::Bytes
        | SchemaKind::String
        | SchemaKind::Any
        | SchemaKind::Ref => Ok(value),
        SchemaKind::Array => restore_array(schema, value, registry),
        SchemaKind::Map => restore_map(schema, value, registry),
        SchemaKind::Union => restore_union(schema, value, registry),
        SchemaKind::Record => restore_record(schema, value, registry),
    }
}

fn restore_record(
    schema: &Schema,
    value: JsonValue,
    registry: &Registry,
) -> Result<JsonValue, AppError> {
    if !schema.union_dispatch.is_empty() {
        return restore_union_dispatch(schema, value, registry);
    }
    match value {
        JsonValue::Array(arr) => restore_record_array(schema, arr, registry),
        JsonValue::Object(obj) => restore_record_object(schema, obj, registry),
        other => Ok(other),
    }
}

fn restore_record_array(
    schema: &Schema,
    items: Vec<JsonValue>,
    registry: &Registry,
) -> Result<JsonValue, AppError> {
    let mut out = JsonMap::new();
    let mut unmapped = 0u64;
    for (idx, item) in items
        .into_iter()
        .enumerate()
        .filter(|(_, item)| !item.is_null())
    {
        let Some(Some(field_idx)) = schema.int_field_index.get(idx) else {
            unmapped += 1;
            continue;
        };
        let field = &schema.fields[*field_idx];
        out.insert(field.name.clone(), restore_json(&field.ty, item, registry)?);
    }
    if unmapped > 0 {
        crate::telemetry::nuverse_unmapped_positions(schema.name.as_deref(), unmapped);
    }
    Ok(JsonValue::Object(out))
}

fn restore_record_object(
    schema: &Schema,
    obj: JsonMap<String, JsonValue>,
    registry: &Registry,
) -> Result<JsonValue, AppError> {
    let mut restored_fields: Vec<Option<JsonValue>> = vec![None; schema.fields.len()];
    let mut leftovers = Vec::new();
    for (key, item) in obj {
        let Some(&field_idx) = schema.str_field_index.get(&key) else {
            leftovers.push((key, item));
            continue;
        };
        if !item.is_null() {
            let field = &schema.fields[field_idx];
            restored_fields[field_idx] = Some(restore_json(&field.ty, item, registry)?);
        }
    }
    let mut out = JsonMap::new();
    for (field_idx, restored) in restored_fields.into_iter().enumerate() {
        if let Some(restored) = restored {
            out.insert(schema.fields[field_idx].name.clone(), restored);
        }
    }
    out.extend(leftovers);
    Ok(JsonValue::Object(out))
}

fn restore_array(
    schema: &Schema,
    value: JsonValue,
    registry: &Registry,
) -> Result<JsonValue, AppError> {
    let Some(items) = &schema.items else {
        return Ok(value);
    };
    let JsonValue::Array(arr) = value else {
        return Ok(value);
    };
    arr.into_iter()
        .map(|item| restore_json(items, item, registry))
        .collect::<Result<Vec<_>, _>>()
        .map(JsonValue::Array)
}

fn restore_map(
    schema: &Schema,
    value: JsonValue,
    registry: &Registry,
) -> Result<JsonValue, AppError> {
    let Some(values) = &schema.values else {
        return Ok(value);
    };
    let JsonValue::Object(obj) = value else {
        return Ok(value);
    };
    let mut out = JsonMap::new();
    for (key, item) in obj {
        out.insert(key, restore_json(values, item, registry)?);
    }
    Ok(JsonValue::Object(out))
}

fn restore_union(
    schema: &Schema,
    value: JsonValue,
    registry: &Registry,
) -> Result<JsonValue, AppError> {
    if value.is_null() {
        return Ok(JsonValue::Null);
    }
    let Some(variant) = schema
        .union_of
        .iter()
        .map(|s| resolve_schema(s, registry))
        .find(|s| !matches!(s.kind, SchemaKind::Null))
    else {
        return Ok(value);
    };
    restore_json(variant, value, registry)
}

fn restore_union_dispatch(
    schema: &Schema,
    value: JsonValue,
    registry: &Registry,
) -> Result<JsonValue, AppError> {
    let mut arr = match value {
        JsonValue::Array(arr) if arr.len() == 2 => arr,
        other => return Ok(other),
    };
    let payload_raw = arr.pop().expect("len checked == 2");
    let discriminator = arr
        .pop()
        .expect("len checked == 2")
        .as_i64()
        .unwrap_or_default();
    let variant = schema
        .union_dispatch
        .iter()
        .find(|variant| variant.key == discriminator)
        .and_then(|variant| registry.get(&variant.ty));
    let payload = if let Some(variant) = variant {
        restore_json(variant, payload_raw, registry)?
    } else {
        payload_raw
    };
    Ok(serde_json::json!({
        "__type": discriminator,
        "value": payload
    }))
}

fn restore_selector(
    value: &mut JsonValue,
    selector: &str,
    schema: &Arc<Schema>,
    registry: &Registry,
) -> Result<(), AppError> {
    let segments = selector
        .split('.')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    restore_selector_segments(value, &segments, schema, registry)
}

fn restore_selector_segments(
    value: &mut JsonValue,
    segments: &[&str],
    schema: &Arc<Schema>,
    registry: &Registry,
) -> Result<(), AppError> {
    let Some((segment, rest)) = segments.split_first() else {
        *value = restore_json(schema, std::mem::take(value), registry)?;
        return Ok(());
    };
    let (field_name, iter_array) = segment
        .strip_suffix("[]")
        .map(|name| (name, true))
        .unwrap_or((*segment, false));

    if field_name.is_empty() {
        if let Some(arr) = value.as_array_mut() {
            for item in arr {
                restore_selector_segments(item, rest, schema, registry)?;
            }
        }
        return Ok(());
    }

    let Some(obj) = value.as_object_mut() else {
        return Ok(());
    };
    let Some(child) = obj.get_mut(field_name) else {
        return Ok(());
    };
    if iter_array {
        if let Some(arr) = child.as_array_mut() {
            for item in arr {
                restore_selector_segments(item, rest, schema, registry)?;
            }
        }
    } else {
        restore_selector_segments(child, rest, schema, registry)?;
    }
    Ok(())
}

fn resolve_schema<'a>(schema: &'a Schema, registry: &'a Registry) -> &'a Schema {
    if matches!(schema.kind, SchemaKind::Ref) {
        if let Some(name) = &schema.name {
            if let Some(real) = registry.get(name) {
                return real;
            }
        }
    }
    schema
}

/// A leaf schema node (primitive / null / any): no fields, items, values or
/// unions. These carry no per-store state, so one canonical Arc per kind is
/// shared process-wide instead of allocating a fresh node per field occurrence
/// (~4.5k field types in the bundle collapse to ~9 shared nodes).
fn leaf_schema(kind: SchemaKind) -> Schema {
    Schema {
        kind,
        name: None,
        fields: Vec::new(),
        items: None,
        values: None,
        union_of: Vec::new(),
        union_dispatch: Vec::new(),
        int_field_index: Vec::new(),
        str_field_index: HashMap::new(),
    }
}

static NULL_NODE: LazyLock<Arc<Schema>> = LazyLock::new(|| Arc::new(leaf_schema(SchemaKind::Null)));
static BOOLEAN_NODE: LazyLock<Arc<Schema>> =
    LazyLock::new(|| Arc::new(leaf_schema(SchemaKind::Boolean)));
static INT_NODE: LazyLock<Arc<Schema>> = LazyLock::new(|| Arc::new(leaf_schema(SchemaKind::Int)));
static LONG_NODE: LazyLock<Arc<Schema>> = LazyLock::new(|| Arc::new(leaf_schema(SchemaKind::Long)));
static FLOAT_NODE: LazyLock<Arc<Schema>> =
    LazyLock::new(|| Arc::new(leaf_schema(SchemaKind::Float)));
static DOUBLE_NODE: LazyLock<Arc<Schema>> =
    LazyLock::new(|| Arc::new(leaf_schema(SchemaKind::Double)));
static BYTES_NODE: LazyLock<Arc<Schema>> =
    LazyLock::new(|| Arc::new(leaf_schema(SchemaKind::Bytes)));
static STRING_NODE: LazyLock<Arc<Schema>> =
    LazyLock::new(|| Arc::new(leaf_schema(SchemaKind::String)));
static ANY_NODE: LazyLock<Arc<Schema>> = LazyLock::new(|| Arc::new(leaf_schema(SchemaKind::Any)));

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bundle(schemas: Vec<JsonValue>, master: HashMap<String, String>) -> NuverseSchemaStore {
        NuverseSchemaStore::from_bundle(NuverseSchemaBundle {
            schemas,
            master,
            api: Vec::new(),
        })
        .unwrap()
    }

    #[test]
    fn restores_int_keyed_record() {
        let schema = json!({
            "type": "record",
            "name": "UserHonor",
            "fields": [
                {"name": "honorId", "type": "int", "msgpack_key": 0},
                {"name": "level", "type": "int", "msgpack_key": 1},
                {"name": "obtainedAt", "type": "long", "msgpack_key": 2}
            ]
        });
        let store = bundle(vec![schema], HashMap::new());
        let value = json!([1001, 2, 1711000000_i64]);
        let restored =
            restore_json(store.schema("UserHonor").unwrap(), value, &store.registry).unwrap();
        assert_eq!(restored["honorId"], json!(1001));
        assert_eq!(restored["level"], json!(2));
        assert_eq!(restored["obtainedAt"], json!(1711000000_i64));
    }

    // Values the bundle cannot place are counted (and warned about once):
    // array positions past a record's schema, master tables without one.
    #[test]
    fn counts_values_the_schema_cannot_place() {
        use crate::telemetry::{names, testing};
        let capture = testing::capture();
        let schema = json!({
            "type": "record",
            "name": "MetricsProbeRecord",
            "fields": [{"name": "id", "type": "int", "msgpack_key": 0}]
        });
        let store = bundle(
            vec![schema],
            HashMap::from([("probeRows".to_string(), "MetricsProbeRecord".to_string())]),
        );
        let restored = store
            .restore_master_row("probeRows", json!([7, "new", null, 9]))
            .unwrap();
        assert_eq!(restored, json!({"id": 7}));
        assert_eq!(capture.counter(names::NUVERSE_UNMAPPED_POSITIONS, &[]), 2);
        store.restore_master_row("probeRows", json!([8])).unwrap();
        assert_eq!(capture.counter(names::NUVERSE_UNMAPPED_POSITIONS, &[]), 2);

        let key = "metricsProbeUnmappedTable";
        for _ in 0..3 {
            assert_eq!(
                store.restore_master_row(key, json!([1])).unwrap(),
                json!([1])
            );
        }
        store.restore_master_whole(key, json!([[1]])).unwrap();
        assert_eq!(
            capture.counter(names::NUVERSE_UNMAPPED_MASTER_KEYS, &[]),
            1,
            "once per key"
        );

        // Rows keyed by name, a compact (column) table and an empty table
        // lose nothing without a schema: they pass through and are not counted.
        let named = json!({"id": 1, "title": "x"});
        assert_eq!(
            store
                .restore_master_row("metricsProbeNamedTable", named.clone())
                .unwrap(),
            named
        );
        let compact = json!({"__ENUM__": {}, "id": [1, 2]});
        assert_eq!(
            store
                .restore_master_whole("metricsProbeCompactTable", compact.clone())
                .unwrap(),
            compact
        );
        store
            .restore_master_whole("metricsProbeNamedRows", json!([{"id": 1}]))
            .unwrap();
        store
            .restore_master_whole("metricsProbeEmptyTable", json!([]))
            .unwrap();
        assert_eq!(capture.counter(names::NUVERSE_UNMAPPED_MASTER_KEYS, &[]), 1);
    }

    #[test]
    fn restores_nested_array() {
        let schema = json!({
            "type": "record",
            "name": "Card",
            "fields": [
                {"name": "id", "type": "int", "msgpack_key": 0},
                {"name": "costs", "msgpack_key": 1, "type": {
                    "type": "array",
                    "items": {
                        "type": "record",
                        "name": "Cost",
                        "fields": [
                            {"name": "resourceId", "type": "int", "msgpack_key": 0},
                            {"name": "quantity", "type": "int", "msgpack_key": 1}
                        ]
                    }
                }}
            ]
        });
        let store = bundle(vec![schema], HashMap::new());
        let value = json!([1, [[100, 10], [200, 20]]]);
        let restored = restore_json(store.schema("Card").unwrap(), value, &store.registry).unwrap();
        assert_eq!(restored["costs"][0]["resourceId"], json!(100));
        assert_eq!(restored["costs"][1]["quantity"], json!(20));
    }

    #[test]
    fn restores_union_dispatch() {
        let schemas = json!([
            {"type":"record","name":"A","fields":[{"name":"x","type":"int","msgpack_key":0}]},
            {"type":"record","name":"UnionBase","fields":[],"msgpack_unions":[{"key":0,"type":"A"}]}
        ]);
        let store = bundle(vec![schemas], HashMap::new());
        let value = json!([0, [42]]);
        let restored =
            restore_json(store.schema("UnionBase").unwrap(), value, &store.registry).unwrap();
        assert_eq!(restored["__type"], json!(0));
        assert_eq!(restored["value"]["x"], json!(42));
    }

    #[test]
    fn restores_api_field_selector() {
        let schema = json!({
            "type": "record",
            "name": "UserCard",
            "fields": [
                {"name": "cardId", "type": "int", "msgpack_key": 0},
                {"name": "level", "type": "int", "msgpack_key": 1}
            ]
        });
        let store = NuverseSchemaStore::from_bundle(NuverseSchemaBundle {
            schemas: vec![schema],
            master: HashMap::new(),
            api: vec![ApiSchemaMapping {
                path: "/event/{eventId}/ranking-border".to_string(),
                schema: None,
                fields: vec![ApiFieldMapping {
                    selector: "borderRankings[].userCard".to_string(),
                    schema: "UserCard".to_string(),
                }],
            }],
        })
        .unwrap();
        let value = json!({"borderRankings":[{"userCard":[100,30]}]});
        let restored = store
            .restore_api_json("/event/123/ranking-border", value)
            .unwrap();
        assert_eq!(
            restored["borderRankings"][0]["userCard"]["cardId"],
            json!(100)
        );
        assert_eq!(
            restored["borderRankings"][0]["userCard"]["level"],
            json!(30)
        );
    }

    #[test]
    fn committed_bundle_restores_user_scoped_ranking_border() {
        let bundle: NuverseSchemaBundle = serde_json::from_str(include_str!(
            "../../Data/structures/6.4.0/nuverse_schema_bundle.json"
        ))
        .unwrap();
        let store = NuverseSchemaStore::from_bundle(bundle).unwrap();
        for path in [
            "/user/{userId}/event/180/ranking-border",
            "/user/7613536587049704235/event/180/ranking-border",
            "/event/180/ranking-border",
        ] {
            let value = json!({"borderRankings":[{"rank":100,"userCard":[85,9]}]});
            let restored = store.restore_api_json(path, value).unwrap();
            assert_eq!(
                restored["borderRankings"][0]["userCard"]["cardId"],
                json!(85),
                "{path}"
            );
        }
    }

    #[test]
    fn restores_object_record_without_duplicate_source_keys() {
        let schema = json!({
            "type": "record",
            "name": "Summary",
            "fields": [
                {"name": "id", "type": "int", "msgpack_key": "Id"},
                {"name": "exchangeCategory", "type": "string", "msgpack_key": "ExchangeCategory"}
            ]
        });
        let store = bundle(vec![schema], HashMap::new());
        let value = json!({"Id": 1, "ExchangeCategory": "normal", "unknownPascal": true});
        let restored =
            restore_json(store.schema("Summary").unwrap(), value, &store.registry).unwrap();
        assert_eq!(restored["id"], json!(1));
        assert_eq!(restored["exchangeCategory"], json!("normal"));
        assert!(restored.get("Id").is_none());
        assert!(restored.get("ExchangeCategory").is_none());
        assert_eq!(restored["unknownPascal"], json!(true));
    }

    #[test]
    fn expands_compact_master_tables() {
        let store = bundle(Vec::new(), HashMap::new());
        let master = json!({
            "compactWidgetItems": {
                "__ENUM__": {"kind": ["normal", "special"]},
                "id": [1, 2, 3],
                "kind": [0, 1, null],
                "name": ["one", "two", "three"]
            },
            "widgetItems": [{"id": 999, "kind": "stale", "name": "stale"}]
        });
        let msgpack = rmp_serde::to_vec(&master).unwrap();

        let restored = store.restore_master_msgpack(&msgpack).unwrap();

        assert_eq!(restored["compactWidgetItems"], master["compactWidgetItems"]);
        assert_eq!(
            restored["widgetItems"],
            json!([
                {"id": 1, "kind": "normal", "name": "one"},
                {"id": 2, "kind": "special", "name": "two"},
                {"id": 3, "kind": null, "name": "three"}
            ])
        );
    }

    #[test]
    fn reports_refs_no_schema_defines() {
        let store = NuverseSchemaStore::from_bundle(NuverseSchemaBundle {
            schemas: vec![
                // A forward ref that is defined later resolves.
                json!({"type": "record", "name": "Outer", "namespace": "Sekai", "fields": [
                    {"name": "inner", "type": "Sekai.Inner", "msgpack_key": 0},
                    {"name": "nested", "type": ["null", "Sekai.Outer/Nested"], "msgpack_key": 1}
                ]}),
                json!({"type": "record", "name": "Inner", "namespace": "Sekai", "fields": []}),
            ],
            master: HashMap::from([
                ("outers".to_string(), "Sekai.Outer".to_string()),
                ("gone".to_string(), "Sekai.Gone".to_string()),
            ]),
            api: vec![ApiSchemaMapping {
                path: "/x".to_string(),
                schema: Some("Sekai.ApiGone".to_string()),
                fields: vec![ApiFieldMapping {
                    selector: "a[]".to_string(),
                    schema: "Sekai.Inner".to_string(),
                }],
            }],
        })
        .unwrap();
        assert_eq!(
            store.unresolved_refs(),
            ["Sekai.ApiGone", "Sekai.Gone", "Sekai.Outer/Nested"]
        );
        // The unresolved field passes through; the resolved one is restored.
        let restored = restore_json(
            store.schema("Sekai.Outer").unwrap(),
            json!([[], [1, 2]]),
            &store.registry,
        )
        .unwrap();
        assert_eq!(restored, json!({"inner": {}, "nested": [1, 2]}));
    }

    #[test]
    fn committed_bundles_report_their_nested_type_refs() {
        // The generator used to emit a nested type's ref as `Outer/Inner`
        // while defining the record as `<namespace>.Inner`: these values have
        // always passed through unrestored. Pinned so a bundle that changes
        // the list is noticed (their output would change).
        let legacy = [
            "Sekai.ApiData.MasterMysekaiFixture/MasterGridSize",
            "Sekai.UserBoostItemRequest/Cost",
            "Sekai.UserCardMasterLessonResponse/UserMasterLessonReward",
            "Sekai.UserGamedata/PaidUnitPrice",
            "Sekai.UserStoryRecommendResponse/UserStoryRecommend",
            "Sekai.UserVirtualLiveChannelResponse/ChannelResponse",
        ];
        for version in ["6.0.0", "6.4.0"] {
            let data = std::fs::read(format!(
                "Data/structures/{version}/nuverse_schema_bundle.json"
            ))
            .unwrap();
            let store = NuverseSchemaStore::from_slice(&data).unwrap();
            assert!(!store.unresolved_refs().is_empty(), "{version}");
            for name in store.unresolved_refs() {
                assert!(legacy.contains(&name.as_str()), "{version}: {name}");
            }
        }
    }

    #[test]
    fn loads_both_versioned_schema_sets() {
        for version in ["6.0.0", "6.4.0"] {
            let root = format!("Data/structures/{version}");
            let data = std::fs::read(format!("{root}/nuverse_schema_bundle.json")).unwrap();
            let store = NuverseSchemaStore::from_slice(&data).unwrap();
            assert!(store.master.len() > 200);
            for name in ["master.avsc", "suite.avsc"] {
                let value: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(format!("{root}/{name}")).unwrap())
                        .unwrap();
                assert!(value.as_array().unwrap().len() > 200);
            }
        }
    }

    #[test]
    fn loads_generated_dummy_dll_bundle() {
        let data = std::fs::read("Data/structures/nuverse_schema_bundle.json").unwrap();
        let store = NuverseSchemaStore::from_slice(&data).unwrap();

        for (key, schema) in [
            ("cardCostume3ds", "Sekai.MasterCardCostume3D"),
            ("character3ds", "Sekai.MasterCharacter3D"),
            (
                "characterArchiveVoices",
                "Sekai.ApiData.MasterCharacterArchiveVoice",
            ),
            ("eventDeckBonuses", "Sekai.MasterEventDeckBonus"),
            ("eventStories", "Sekai.MasterEventStory"),
            ("musicDifficulties", "Sekai.MasterMusicDifficulty"),
            (
                "customProfileCollectionResources",
                "Sekai.CustomProfile.MasterResource",
            ),
            (
                "mysekaiBlueprintMysekaiMaterialCosts",
                "Sekai.ApiData.MasterMysekaiBlueprintMysekaiMaterialCost",
            ),
        ] {
            assert_eq!(store.master.get(key).map(String::as_str), Some(schema));
        }

        let material_summary = store.schema("Sekai.MasterMaterialExchangeSummary").unwrap();
        let field_names: Vec<_> = material_summary
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect();
        assert!(field_names.contains(&"id"));
        assert!(field_names.contains(&"exchangeCategory"));
        assert!(field_names.contains(&"materialExchanges"));
        assert!(!field_names.contains(&"Id"));
        assert!(!field_names.contains(&"ExchangeCategory"));
        assert!(!field_names.contains(&"MaterialExchanges"));

        let api_value = json!({"rankings":[{"userCard":[100,30,1,2,3,4,5,0,"done","normal",0,1711000000_i64,[[1,"read",["ok"],true]]]}]});
        let api_restored = store
            .restore_api_json(
                "/user/{userId}/event/123/ranking?rankingViewType=top100",
                api_value,
            )
            .unwrap();
        assert_eq!(
            api_restored["rankings"][0]["userCard"]["cardId"],
            json!(100)
        );
        assert_eq!(
            api_restored["rankings"][0]["userCard"]["episodes"][0]["cardEpisodeId"],
            json!(1)
        );

        let master = json!({
            "actionSets": [[1, 2, "scenario", false, null, "script", null, [1, 2], null, null, 0]]
        });
        let msgpack = rmp_serde::to_vec(&master).unwrap();
        let restored = store.restore_master_msgpack(&msgpack).unwrap();
        assert_eq!(restored["actionSets"][0]["id"], json!(1));
        assert_eq!(restored["actionSets"][0]["characterIds"], json!([1, 2]));
    }
}
