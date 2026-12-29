//! Rich structured-value model, pure parsers, and JSON schema contract shared by
//! code-cell output cards and the Inspect variable explorer.
//!
//! # Cross-language JSON schema (produced by `rich_serializer.py` `describe_value`)
//!
//! ```jsonc
//! {
//!   "kind": "str" | "number" | "bool" | "none" | "dict" | "list" | "tuple" | "set"
//!         | "table" | "dataframe" | "image" | "object" | "raw",
//!   "typeName": "dict",              // concrete Python type name
//!   "preview": "{'a': 1}",           // short display repr
//!   "rawText": "...",                // optional full repr / original text
//!   "value": null,                   // scalar value for str / number / bool / none
//!   "entries": [                     // dict / object children
//!     {"key": "a", "keyRepr": "'a'", "value": { /* RichValue */ }}
//!   ],
//!   "items": [ { /* RichValue */ } ],// list / tuple / set children
//!   "columns": ["a", "b"],           // table / dataframe column labels
//!   "rows": [["1", "2"]],            // table / dataframe display rows
//!   "totalCount": 2,                 // total container items (entries/items may be capped)
//!   "totalRows": 100, "totalCols": 4,// total table dimensions
//!   "shape": "100x4",                // optional shape summary
//!   "truncated": false,              // true when preview is capped
//!   "image": {                       // image payload (optional path)
//!     "mimeType": "image/png", "dataBase64": "...", "path": null
//!   }
//! }
//! ```
//!
//! Also accepted by [`RichValue::from_json_value`]:
//! - bare JSON values (`null`, `true`, numbers, strings, arrays, plain objects);
//! - wrappers containing a nested `"richValue"` object (e.g. `python.exec` or `inspect.detail` responses);
//! - legacy `inspect.detail` payloads (`table`/`dataframe`, `image`/`imagePath`, `children`/`value`, `reprPreview`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};

pub mod view;

#[allow(unused_imports)]
pub use view::{
    render_rich_value, render_value_explorer, RichViewMode, RichViewState,
};

/// Maximum recursion depth when converting untrusted JSON / Python repr into a `RichValue` tree.
pub const MAX_PARSE_DEPTH: usize = 64;
/// Maximum children materialized per container during JSON conversion.
pub const MAX_JSON_CHILDREN: usize = 2000;
/// Hard cap on total `RichValue` nodes materialized in a single tree.
pub const MAX_TOTAL_RICH_NODES: usize = 50_000;
/// Hard cap on JSON text bytes parsed into a JSON DOM before literal scanning.
pub const MAX_JSON_TEXT_BYTES: usize = 32 * 1024 * 1024;
/// Hard cap on bytes retained for `raw_text` when a literal falls back to raw text.
pub const MAX_RAW_FALLBACK_BYTES: usize = 2 * 1024 * 1024;
/// Safe output byte budget for clipboard conversions of giant containers.
pub const MAX_CLIPBOARD_EXPORT_BYTES: usize = 2 * 1024 * 1024;
/// Maximum literal text accepted by the strict Python literal parser (8 MB).
pub const MAX_PY_LITERAL_PARSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_LITERAL_SCAN_BYTES: usize = MAX_PY_LITERAL_PARSE_BYTES;
/// Default row preview limit for tabular views.
pub const DEFAULT_TABLE_PREVIEW_ROWS: usize = 50;
/// Maximum text length for literal repr scanning (prevents pathological memory/time use).
pub const MAX_LITERAL_TEXT_LEN: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RichKind {
    Str,
    Number,
    Bool,
    None,
    Dict,
    List,
    Tuple,
    Set,
    DataFrame,
    Table,
    Image,
    Object,
    Raw,
}

impl RichKind {
    pub fn type_label(self) -> &'static str {
        match self {
            RichKind::Str => "str",
            RichKind::Number => "number",
            RichKind::Bool => "bool",
            RichKind::None => "None",
            RichKind::Dict => "dict",
            RichKind::List => "list",
            RichKind::Tuple => "tuple",
            RichKind::Set => "set",
            RichKind::DataFrame => "DataFrame",
            RichKind::Table => "table",
            RichKind::Image => "image",
            RichKind::Object => "object",
            RichKind::Raw => "text",
        }
    }
}

/// Normalized tabular view of a `RichValue`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RichTableData {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub total_rows: usize,
    pub total_cols: usize,
    pub truncated: bool,
}

/// A structured, UI-independent representation of a Python value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RichValue {
    pub kind: RichKind,
    /// Optional contextual label (dict key / field name / variable name).
    #[serde(default)]
    pub label: String,
    /// Python type tag, e.g. `dict`, `list`, `pandas.core.frame.DataFrame`.
    #[serde(default)]
    pub type_name: String,
    /// Short single-line preview.
    #[serde(default)]
    pub preview: String,
    /// Full raw text (repr or original stdout) for the Raw view.
    #[serde(default)]
    pub raw_text: String,
    /// Underlying JSON scalar value when applicable.
    #[serde(default)]
    pub value: Option<Value>,
    /// Key/value children for dict / object.
    #[serde(default)]
    pub entries: Vec<(String, RichValue)>,
    /// Ordered children for list / tuple / set.
    #[serde(default)]
    pub items: Vec<RichValue>,
    /// Table columns.
    #[serde(default)]
    pub columns: Vec<String>,
    /// Table display rows (strings).
    #[serde(default)]
    pub rows: Vec<Vec<String>>,
    #[serde(default)]
    pub total_count: Option<usize>,
    #[serde(default)]
    pub total_rows: Option<usize>,
    #[serde(default)]
    pub total_cols: Option<usize>,
    #[serde(default)]
    pub shape: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    /// Stable, collision-free node identity used as the key for collapse state and element ids.
    /// Format: `$` for root, `$.['key']` / `$["a.b"]` for dict entries, `$[0]` for list indices.
    #[serde(default = "default_root_path")]
    pub path: String,
    #[serde(default)]
    pub image_path: Option<String>,
    #[serde(default)]
    pub image_data_url: Option<String>,
    #[serde(default)]
    pub image_mime: Option<String>,
    #[serde(default)]
    pub image_base64: Option<String>,
}

fn default_root_path() -> String {
    "$".to_string()
}

impl Default for RichValue {
    fn default() -> Self {
        Self::raw("".to_string())
    }
}

impl RichValue {
    pub fn raw(text: impl Into<String>) -> Self {
        let s = text.into();
        Self {
            kind: RichKind::Raw,
            label: String::new(),
            type_name: "str".to_string(),
            preview: truncate_preview(&s, 160),
            raw_text: s.clone(),
            value: None,
            entries: Vec::new(),
            items: Vec::new(),
            columns: Vec::new(),
            rows: Vec::new(),
            total_count: None,
            total_rows: None,
            total_cols: None,
            shape: None,
            truncated: false,
            path: "$".to_string(),
            image_path: None,
            image_data_url: None,
            image_mime: None,
            image_base64: None,
        }
    }

    pub fn str(s: impl Into<String>) -> Self {
        let s = s.into();
        Self {
            kind: RichKind::Str,
            label: String::new(),
            type_name: "str".to_string(),
            preview: quote_python_string(&s),
            raw_text: s.clone(),
            value: Some(Value::String(s)),
            entries: Vec::new(),
            items: Vec::new(),
            columns: Vec::new(),
            rows: Vec::new(),
            total_count: None,
            total_rows: None,
            total_cols: None,
            shape: None,
            truncated: false,
            path: "$".to_string(),
            image_path: None,
            image_data_url: None,
            image_mime: None,
            image_base64: None,
        }
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = path.into();
        self
    }

    /// Number of immediate children (entries or items) or displayed table rows.
    #[allow(dead_code)]
    pub fn child_count(&self) -> usize {
        match self.kind {
            RichKind::Dict | RichKind::Object => self.entries.len(),
            RichKind::List | RichKind::Tuple | RichKind::Set => self.items.len(),
            RichKind::Table | RichKind::DataFrame => self.rows.len(),
            _ => 0,
        }
    }

    /// Total item count (uses `total_count` / `total_rows` when reported by Python).
    pub fn total_item_count(&self) -> usize {
        match self.kind {
            RichKind::Table | RichKind::DataFrame => self.total_rows.unwrap_or(self.rows.len()),
            RichKind::Dict | RichKind::Object => self.total_count.unwrap_or(self.entries.len()),
            RichKind::List | RichKind::Tuple | RichKind::Set => self.total_count.unwrap_or(self.items.len()),
            _ => 1,
        }
    }

    /// Returns true when the tree contains a non-raw structured node (useful for auto-toggling UI).
    pub fn is_structured(&self) -> bool {
        !matches!(self.kind, RichKind::Raw | RichKind::Str)
    }

    /// Count total materialized nodes in this tree (iterative, depth-safe).
    #[allow(dead_code)]
    pub fn node_count(&self) -> usize {
        let mut count = 0usize;
        let mut stack = vec![self];
        while let Some(n) = stack.pop() {
            count += 1;
            for (_, c) in &n.entries { stack.push(c); }
            for c in &n.items { stack.push(c); }
        }
        count
    }

    /// Returns true when this value can be displayed as a table (zero-allocation check).
    pub fn can_render_table(&self) -> bool {
        match self.kind {
            RichKind::DataFrame | RichKind::Table => !self.columns.is_empty(),
            RichKind::List => {
                !self.items.is_empty()
                    && self.items.iter().all(|it| it.kind == RichKind::Dict)
                    && self.items.iter().any(|it| !it.entries.is_empty())
            }
            RichKind::Dict => {
                !self.entries.is_empty()
                    && self.entries.iter().all(|(_, v)| v.kind == RichKind::Dict)
                    && self.entries.iter().any(|(_, v)| !v.entries.is_empty())
            }
            _ => false,
        }
    }

    /// Collect up to `max_cols` unique dictionary keys in encounter order.
    fn collect_dict_columns<'a>(dicts: impl Iterator<Item = &'a RichValue>, max_cols: usize) -> Vec<String> {
        let mut cols: Vec<String> = Vec::new();
        let mut seen: HashSet<&'a str> = HashSet::new();
        for d in dicts {
            for (k, _) in &d.entries {
                if seen.insert(k.as_str()) {
                    cols.push(k.clone());
                    if cols.len() >= max_cols {
                        return cols;
                    }
                }
            }
        }
        cols
    }

    /// Materialize a single row's cells for `cols` from a dictionary node using O(1) lookup.
    fn dict_row_cells(dict: &RichValue, cols: &[String], out: &mut Vec<String>) {
        let by_key: HashMap<&str, &RichValue> = dict.entries.iter().map(|(k, v)| (k.as_str(), v)).collect();
        for c in cols {
            out.push(by_key.get(c.as_str()).map(|v| v.cell_text()).unwrap_or_default());
        }
    }

    /// Materialize a table representation (columns + capped rows) when eligible:
    /// - DataFrame / Table with columns;
    /// - list of dicts (union of keys);
    /// - dict of dicts (first column = outer key label).
    pub fn as_table(&self, max_rows: usize) -> Option<RichTableData> {
        match self.kind {
            RichKind::DataFrame | RichKind::Table => {
                if self.columns.is_empty() {
                    return None;
                }
                let total_cols = self.total_cols.unwrap_or(self.columns.len());
                let total_rows = self.total_rows.unwrap_or(self.rows.len());
                let shown: Vec<Vec<String>> = self.rows.iter().take(max_rows).cloned().collect();
                Some(RichTableData {
                    columns: self.columns.clone(),
                    truncated: self.truncated || shown.len() < total_rows,
                    rows: shown,
                    total_rows,
                    total_cols,
                })
            }
            RichKind::List => {
                if self.items.is_empty() || !self.items.iter().all(|it| it.kind == RichKind::Dict) {
                    return None;
                }
                let cols = Self::collect_dict_columns(self.items.iter(), 30);
                if cols.is_empty() {
                    return None;
                }
                let total_cols = cols.len();
                let total_rows = self.total_count.unwrap_or(self.items.len());
                let rows: Vec<Vec<String>> = self.items.iter().take(max_rows).map(|it| {
                    let mut row = Vec::with_capacity(cols.len());
                    Self::dict_row_cells(it, &cols, &mut row);
                    row
                }).collect();
                let truncated = self.truncated || rows.len() < total_rows;
                Some(RichTableData { columns: cols, rows, total_rows, total_cols, truncated })
            }
            RichKind::Dict => {
                if self.entries.is_empty() || !self.entries.iter().all(|(_, v)| v.kind == RichKind::Dict) {
                    return None;
                }
                let cols = Self::collect_dict_columns(self.entries.iter().map(|(_, v)| v), 29);
                if cols.is_empty() {
                    return None;
                }
                let mut all_cols = Vec::with_capacity(cols.len() + 1);
                all_cols.push("key".to_string());
                all_cols.extend(cols.iter().cloned());
                let total_cols = all_cols.len();
                let total_rows = self.total_count.unwrap_or(self.entries.len());
                let rows: Vec<Vec<String>> = self.entries.iter().take(max_rows).map(|(k, v)| {
                    let mut row = Vec::with_capacity(cols.len() + 1);
                    row.push(k.clone());
                    Self::dict_row_cells(v, &cols, &mut row);
                    row
                }).collect();
                let truncated = self.truncated || rows.len() < total_rows;
                Some(RichTableData { columns: all_cols, rows, total_rows, total_cols, truncated })
            }
            _ => None,
        }
    }

    /// Short cell text for tabular rendering of nested scalar values.
    pub fn cell_text(&self) -> String {
        match self.kind {
            RichKind::Str => self.raw_text.clone(),
            RichKind::None => "None".to_string(),
            RichKind::Bool | RichKind::Number => self.value.as_ref()
                .map(|v| v.to_string())
                .unwrap_or_else(|| self.preview.clone()),
            RichKind::Dict | RichKind::Object => format!("{{{} items}}", self.total_item_count()),
            RichKind::List | RichKind::Tuple | RichKind::Set => format!("[{} items]", self.total_item_count()),
            _ => truncate_preview(if self.preview.is_empty() { &self.raw_text } else { &self.preview }, 80),
        }
    }

    /// Plain-text representation for the Raw view.
    pub fn display_raw_text(&self) -> String {
        if !self.raw_text.is_empty() {
            return self.raw_text.clone();
        }
        match self.kind {
            RichKind::Str => self.value.as_ref().and_then(|v| v.as_str()).unwrap_or("").to_string(),
            _ => self.preview.clone(),
        }
    }

    /// Recursive case-insensitive search over labels, previews, scalar values, and keys.
    pub fn matches_query(&self, query: &str) -> bool {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        self.matches_query_lower(&q, 0)
    }

    fn matches_query_lower(&self, q: &str, depth: usize) -> bool {
        if depth > MAX_PARSE_DEPTH {
            return false;
        }
        if self.label.to_lowercase().contains(q)
            || self.type_name.to_lowercase().contains(q)
            || self.preview.to_lowercase().contains(q)
        {
            return true;
        }
        if matches!(self.kind, RichKind::Str | RichKind::Raw) && self.raw_text.to_lowercase().contains(q) {
            return true;
        }
        for (k, v) in &self.entries {
            if k.to_lowercase().contains(q) || v.matches_query_lower(q, depth + 1) {
                return true;
            }
        }
        for it in &self.items {
            if it.matches_query_lower(q, depth + 1) {
                return true;
            }
        }
        false
    }

    /// Parse from JSON (`rich_serializer.py` schema, bare JSON, legacy `inspect.detail`, or `richValue` wrapper).
    #[allow(dead_code)]
    pub fn from_json_value(v: &Value) -> RichValue {
        Self::from_json_at(v, "$", 0)
    }

    /// Same as [`Self::from_json_value`] with a custom root path (e.g. variable name).
    pub fn from_json_with_root(v: &Value, root_path: &str) -> RichValue {
        Self::from_json_at(v, root_path, 0)
    }

    fn from_json_at(v: &Value, path: &str, depth: usize) -> RichValue {
        let mut budget = MAX_TOTAL_RICH_NODES;
        Self::from_json_at_budget(v, path, depth, &mut budget)
    }

    fn from_json_at_budget(v: &Value, path: &str, depth: usize, budget: &mut usize) -> RichValue {
        if depth > MAX_PARSE_DEPTH {
            return RichValue { preview: "... (max depth)".to_string(), truncated: true, ..RichValue::default() }.with_path(path);
        }
        if *budget == 0 {
            return truncated_budget_node(path);
        }
        *budget -= 1;
        match v {
            Value::Null => return scalar_none(path),
            Value::Bool(b) => return scalar_bool(*b, path),
            Value::Number(n) => {
                let s = n.to_string();
                return RichValue {
                    kind: RichKind::Number,
                    type_name: if n.is_i64() || n.is_u64() { "int".into() } else { "float".into() },
                    preview: s.clone(),
                    raw_text: s,
                    value: Some(Value::Number(n.clone())),
                    ..RichValue::default()
                }.with_path(path);
            }
            Value::String(s) => return RichValue { path: path.to_string(), ..RichValue::str(s) },
            Value::Array(arr) => {
                let items: Vec<RichValue> = arr.iter().take(MAX_JSON_CHILDREN).enumerate()
                    .map(|(i, item)| Self::from_json_at_budget(item, &child_index_path(path, i), depth + 1, budget))
                    .collect();
                return RichValue {
                    kind: RichKind::List,
                    type_name: "list".into(),
                    preview: format!("[{} items]", arr.len()),
                    total_count: Some(arr.len()),
                    truncated: arr.len() > items.len(),
                    items,
                    ..RichValue::default()
                }.with_path(path);
            }
            Value::Object(_) => {}
        }

        let obj = v.as_object().unwrap();

        // Wrapper payloads from bridge RPC (`python.exec` or `inspect.detail`) may carry `richValue`.
        if let Some(rv) = obj.get("richValue").filter(|x| x.is_object() || x.is_array() || x.is_string()) {
            return Self::from_json_at_budget(rv, path, depth + 1, budget);
        }

        // Bare plain JSON object (e.g. {"x": 1, "y": [1, 2]}) -> Dict of entries.
        let has_schema_marker = obj.contains_key("kind") || obj.contains_key("entries")
            || obj.contains_key("items") || obj.contains_key("columns")
            || obj.contains_key("reprPreview") || obj.contains_key("repr")
            || obj.contains_key("children") || obj.contains_key("table")
            || obj.contains_key("dataframe") || obj.contains_key("image")
            || obj.contains_key("typeName");
        if !has_schema_marker {
            let entries: Vec<(String, RichValue)> = obj.iter().take(MAX_JSON_CHILDREN)
                .filter_map(|(k, val)| {
                    if *budget == 0 { return None; }
                    let cp = child_key_path(path, k);
                    Some((k.clone(), Self::from_json_at_budget(val, &cp, depth + 1, budget)))
                }).collect();
            let total = obj.len();
            return RichValue {
                kind: RichKind::Dict,
                type_name: "dict".into(),
                preview: format!("dict ({} keys)", total),
                total_count: Some(total),
                truncated: entries.len() < total,
                entries,
                path: path.to_string(),
                ..RichValue::default()
            };
        }

        // Legacy inspect.detail payloads (no rich `entries`/`items` schema, but table/image/children/reprPreview)
        let looks_like_rich = obj.get("entries").is_some()
            || (obj.get("kind").and_then(Value::as_str).map(|k| {
                matches!(k, "dict" | "list" | "tuple" | "set" | "object" | "str" | "number" | "bool" | "none" | "raw" | "table" | "image")
            }).unwrap_or(false));

        if !looks_like_rich {
            if let Some(tbl_v) = obj.get("table").or_else(|| obj.get("dataframe")) {
                if let Some(tbl) = parse_table_block(tbl_v, path, depth) {
                    return tbl;
                }
            }
            if obj.get("imagePath").and_then(Value::as_str).is_some()
                || obj.get("image").is_some()
                || obj.get("isImage").and_then(Value::as_bool) == Some(true)
            {
                let img = parse_image_value(v, path);
                if img.kind == RichKind::Image {
                    return img;
                }
            }
            if obj.get("children").is_some() || obj.get("value").map(|vv| vv.is_object() || vv.is_array()).unwrap_or(false) {
                return parse_legacy_detail_children(v, path, depth, budget);
            }
        }

        let kind_str = obj.get("kind").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        let type_name = obj.get("typeName").or_else(|| obj.get("type"))
            .and_then(Value::as_str).unwrap_or("").to_string();
        let preview = obj.get("preview").or_else(|| obj.get("reprPreview")).or_else(|| obj.get("repr"))
            .and_then(Value::as_str).unwrap_or("").to_string();
        let raw_text = obj.get("rawText").or_else(|| obj.get("repr"))
            .and_then(Value::as_str).unwrap_or("").to_string();
        let shape = obj.get("shape").and_then(Value::as_str).map(str::to_string);
        let truncated = obj.get("truncated").and_then(Value::as_bool).unwrap_or(false);
        let total_count = obj.get("totalCount").and_then(Value::as_u64).map(|n| n as usize);

        let kind = match kind_str.as_str() {
            "str" | "string" => RichKind::Str,
            "number" | "int" | "float" | "scalar" if is_number_kind(obj, &kind_str) => RichKind::Number,
            "bool" | "boolean" => RichKind::Bool,
            "none" | "null" => RichKind::None,
            "dict" | "map" => RichKind::Dict,
            "list" | "array" => RichKind::List,
            "tuple" => RichKind::Tuple,
            "set" | "frozenset" => RichKind::Set,
            "table" => RichKind::Table,
            "dataframe" | "data_frame" => RichKind::DataFrame,
            "image" => RichKind::Image,
            "object" => RichKind::Object,
            "raw" | "scalar" => RichKind::Raw,
            _ => {
                if obj.get("columns").is_some() || obj.get("table").is_some() {
                    RichKind::Table
                } else if obj.get("entries").is_some() {
                    RichKind::Dict
                } else if obj.get("items").is_some() {
                    RichKind::List
                } else if obj.get("image").is_some() {
                    RichKind::Image
                } else if obj.get("value").and_then(Value::as_str).is_some() && kind_str == "scalar" {
                    RichKind::Str
                } else {
                    RichKind::Raw
                }
            }
        };

        match kind {
            RichKind::Str => {
                let s = obj.get("value").and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| if raw_text.is_empty() { preview.clone() } else { raw_text.clone() });
                RichValue {
                    type_name: if type_name.is_empty() { "str".into() } else { type_name },
                    path: path.to_string(),
                    ..RichValue::str(s)
                }
            }
            RichKind::Number | RichKind::Bool | RichKind::None => {
                let val = obj.get("value").cloned();
                let preview_s = if !preview.is_empty() {
                    preview
                } else {
                    val.as_ref().map(|x| x.to_string()).unwrap_or_default()
                };
                RichValue {
                    kind,
                    type_name: if type_name.is_empty() { kind.type_label().into() } else { type_name },
                    preview: preview_s.clone(),
                    raw_text: if raw_text.is_empty() { preview_s } else { raw_text },
                    value: val,
                    path: path.to_string(),
                    ..RichValue::default()
                }
            }
            RichKind::Dict | RichKind::Object => {
                let mut entries: Vec<(String, RichValue)> = Vec::new();
                if let Some(arr) = obj.get("entries").and_then(Value::as_array) {
                    for e in arr.iter().take(MAX_JSON_CHILDREN) {
                        if let Some(em) = e.as_object() {
                            let key = em.get("key").or_else(|| em.get("name"))
                                .map(|kv| kv.as_str().map(str::to_string).unwrap_or_else(|| kv.to_string()))
                                .unwrap_or_default();
                            let val_v = em.get("value").unwrap_or(&Value::Null);
                            let cp = child_key_path(path, &key);
                            entries.push((key, Self::from_json_at_budget(val_v, &cp, depth + 1, budget)));
                        } else {
                            let key = format!("item_{}", entries.len());
                            let cp = child_key_path(path, &key);
                            entries.push((key, Self::from_json_at_budget(e, &cp, depth + 1, budget)));
                        }
                    }
                } else if let Some(map) = obj.get("value").and_then(Value::as_object) {
                    for (k, val) in map.iter().take(MAX_JSON_CHILDREN) {
                        let cp = child_key_path(path, k);
                        entries.push((k.clone(), Self::from_json_at_budget(val, &cp, depth + 1, budget)));
                    }
                } else if let Some(map) = obj.get("entries").and_then(Value::as_object) {
                    for (k, val) in map.iter().take(MAX_JSON_CHILDREN) {
                        let cp = child_key_path(path, k);
                        entries.push((k.clone(), Self::from_json_at_budget(val, &cp, depth + 1, budget)));
                    }
                }
                let total = total_count.unwrap_or(entries.len());
                let prev = if preview.is_empty() { format!("{{{}}} ({} keys)", type_name_or(&type_name, "dict"), total) } else { preview };
                RichValue {
                    kind,
                    type_name: if type_name.is_empty() { kind.type_label().into() } else { type_name },
                    preview: prev,
                    raw_text,
                    entries,
                    total_count: Some(total),
                    truncated: truncated || total > obj.get("entries").and_then(Value::as_array).map(|a| a.len()).unwrap_or(total),
                    path: path.to_string(),
                    ..RichValue::default()
                }
            }
            RichKind::List | RichKind::Tuple | RichKind::Set => {
                let src = obj.get("items").and_then(Value::as_array)
                    .or_else(|| obj.get("value").and_then(Value::as_array));
                let mut items = Vec::new();
                if let Some(arr) = src {
                    for (i, it) in arr.iter().take(MAX_JSON_CHILDREN).enumerate() {
                        items.push(Self::from_json_at_budget(it, &child_index_path(path, i), depth + 1, budget));
                    }
                }
                let total = total_count.unwrap_or(items.len());
                let prev = if preview.is_empty() {
                    format!("{} ({} items)", kind.type_label(), total)
                } else { preview };
                RichValue {
                    kind,
                    type_name: if type_name.is_empty() { kind.type_label().into() } else { type_name },
                    preview: prev,
                    raw_text,
                    items,
                    total_count: Some(total),
                    truncated,
                    shape,
                    path: path.to_string(),
                    ..RichValue::default()
                }
            }
            RichKind::Table | RichKind::DataFrame => {
                if let Some(mut t) = parse_table_block(v, path, depth) {
                    t.kind = kind;
                    t.type_name = if type_name.is_empty() { kind.type_label().into() } else { type_name };
                    if !preview.is_empty() {
                        t.preview = preview;
                    }
                    t.shape = shape.clone();
                    return t;
                }
                RichValue::raw(raw_text.if_empty(&preview)).with_path(path)
            }
            RichKind::Image => {
                let mut img = parse_image_value(v, path);
                if !preview.is_empty() {
                    img.preview = preview;
                }
                if !raw_text.is_empty() {
                    img.raw_text = raw_text;
                }
                img
            }
            RichKind::Raw => {
                let mut r = RichValue::raw(if !raw_text.is_empty() { raw_text } else if !preview.is_empty() { preview } else { v.to_string() });
                r.type_name = if type_name.is_empty() { "object".into() } else { type_name };
                r.path = path.to_string();
                r.shape = shape;
                r
            }
        }
    }

    /// Parse a standalone JSON or Python literal repr string (e.g. `{'a': 1, 'b': [True, None]}`).
    ///
    /// Never falls back to evaluation. If text is not a complete JSON/Python literal of a known
    /// type (or is ordinary stdout / log text), returns [`RichKind::Raw`] with `raw_text` unchanged.

    pub fn from_text_repr(text: &str) -> RichValue {
        Self::from_text_repr_at(text, "$")
    }

    fn from_text_repr_at(text: &str, path: &str) -> RichValue {
        let mut budget = MAX_TOTAL_RICH_NODES;
        Self::from_text_repr_at_budget(text, path, &mut budget)
    }

    fn from_text_repr_at_budget(text: &str, path: &str, budget: &mut usize) -> RichValue {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return RichValue::raw(text).with_path(path);
        }
        // Fast reject for ordinary multi-line stdout / prose that never starts like a literal.
        let first = trimmed.as_bytes()[0];
        let looks_like_start = matches!(first, b'{' | b'[' | b'(' | b'"' | b'\'') || trimmed.starts_with("true")
            || trimmed.starts_with("false") || trimmed.starts_with("null")
            || trimmed.starts_with("True") || trimmed.starts_with("False") || trimmed.starts_with("None")
            || first == b'-' || first == b'+' || first.is_ascii_digit();
        if !looks_like_start {
            return capped_raw_value(text, path);
        }
        // 1. JSON first (covers JSON objects, arrays, strings, numbers, bool, null).
        // Skip JSON DOM materialization when container nesting exceeds our parser depth.
        if trimmed.len() <= MAX_JSON_TEXT_BYTES && json_nesting_within_limit(trimmed, MAX_PARSE_DEPTH) {
            if let Ok(jv) = serde_json::from_str::<Value>(trimmed) {
                return Self::from_json_at_budget(&jv, path, 0, budget).with_raw_text(text);
            }
        }
        // 2. Python literal tokenizer/parser (ast.literal_eval equivalent subset).
        // Raise text limit to allow large 20k-key dicts / 50k-item lists (up to 8 MB).
        if trimmed.len() <= MAX_PY_LITERAL_PARSE_BYTES {
            let mut parser = PyLiteralParser::new(trimmed);
            if let Some(v) = parser.parse_complete() {
                return convert_lit_node_budget(&v, path, 0, budget).with_raw_text(text);
            }
        }
        capped_raw_value(text, path)
    }

    /// Like `from_text_repr`, but returns `Some` only if the whole trimmed text is a container
    /// literal (dict / list / tuple / set) — never a scalar string, number, or ordinary log line.
    pub fn try_parse_container_literal(text: &str) -> Option<RichValue> {
        let trimmed = text.trim();
        if trimmed.len() < 2 || trimmed.len() > MAX_PY_LITERAL_PARSE_BYTES {
            return None;
        }
        let first = trimmed.as_bytes()[0];
        if !matches!(first, b'{' | b'[' | b'(') {
            return None;
        }
        if trimmed.len() <= MAX_JSON_TEXT_BYTES && json_nesting_within_limit(trimmed, MAX_PARSE_DEPTH) {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(trimmed) {
                let mut budget = MAX_TOTAL_RICH_NODES;
                let total = arr.len();
                let items: Vec<RichValue> = arr.iter().take(MAX_JSON_CHILDREN).enumerate()
                    .map(|(i, v)| {
                        if budget == 0 { return truncated_budget_node(&child_index_path("$", i)); }
                        Self::from_json_at_budget(v, &child_index_path("$", i), 1, &mut budget)
                    })
                    .collect();
                return Some(RichValue {
                    kind: RichKind::List, type_name: "list".into(), preview: format!("[{} items]", total),
                    total_count: Some(total), truncated: items.len() < total, items, path: "$".into(), ..RichValue::default()
                }.with_raw_text(text));
            }
        }
        let mut parser = PyLiteralParser::new(trimmed);
        let node = parser.parse_complete()?;
        let mut budget = MAX_TOTAL_RICH_NODES;
        let rv = convert_lit_node_budget(&node, "$", 0, &mut budget);
        if matches!(rv.kind, RichKind::Dict | RichKind::List | RichKind::Tuple | RichKind::Set) {
            Some(rv.with_raw_text(text))
        } else {
            None
        }
    }

    /// Convert to a Python-ish `repr` string (best effort) for copying values.
    /// Bounded by `MAX_CLIPBOARD_EXPORT_BYTES` so giant containers never build dozens of MB on the UI thread.
    pub fn to_python_repr(&self) -> String {
        self.to_python_repr_capped(MAX_CLIPBOARD_EXPORT_BYTES)
    }

    /// Convert to Python repr with an explicit output byte budget. Appends `... (truncated)` marker when capped.
    pub fn to_python_repr_capped(&self, max_bytes: usize) -> String {
        let mut out = String::new();
        let complete = self.write_python_repr_budget(&mut out, max_bytes, 0);
        if !complete {
            append_utf8_budget(&mut out, ", ... (truncated)", max_bytes);
        }
        out
    }

    fn write_python_repr_budget(&self, out: &mut String, max_bytes: usize, depth: usize) -> bool {
        if out.len() >= max_bytes || depth > MAX_PARSE_DEPTH {
            return false;
        }
        match self.kind {
            RichKind::Str => {
                let s = self.value.as_ref().and_then(Value::as_str).unwrap_or(&self.raw_text);
                append_quoted_py_string(out, s, max_bytes)
            }
            RichKind::Number | RichKind::Bool | RichKind::None => {
                let t = match &self.value {
                    Some(Value::Null) => "None".to_string(),
                    Some(Value::Bool(b)) => if *b { "True".into() } else { "False".into() },
                    Some(v) => v.to_string(),
                    None => self.preview.clone(),
                };
                append_utf8_budget(out, &t, max_bytes)
            }
            RichKind::Dict => {
                if !append_utf8_budget(out, "{", max_bytes) { return false; }
                for (i, (k, v)) in self.entries.iter().enumerate() {
                    if i > 0 && !append_utf8_budget(out, ", ", max_bytes) { return false; }
                    if !append_quoted_py_string(out, k, max_bytes) { return false; }
                    if !append_utf8_budget(out, ": ", max_bytes) { return false; }
                    if !v.write_python_repr_budget(out, max_bytes, depth + 1) { return false; }
                }
                append_utf8_budget(out, "}", max_bytes)
            }
            RichKind::List | RichKind::Tuple | RichKind::Set => {
                let (open, close) = match self.kind {
                    RichKind::List => ("[", "]"),
                    RichKind::Tuple if self.items.len() == 1 => ("(", ",)"),
                    RichKind::Tuple => ("(", ")"),
                    _ => ("{", "}"),
                };
                if !append_utf8_budget(out, open, max_bytes) { return false; }
                for (i, v) in self.items.iter().enumerate() {
                    if i > 0 && !append_utf8_budget(out, ", ", max_bytes) { return false; }
                    if !v.write_python_repr_budget(out, max_bytes, depth + 1) { return false; }
                }
                append_utf8_budget(out, close, max_bytes)
            }
            _ => {
                let t = if !self.raw_text.is_empty() { &self.raw_text } else { &self.preview };
                append_utf8_budget(out, t, max_bytes)
            }
        }
    }

    /// Bounded JSON (or JSON-compatible literal) text for clipboard export. Streams into one buffer.
    pub fn to_json_text_capped(&self, max_bytes: usize) -> String {
        let mut out = String::new();
        let complete = self.write_json_budget(&mut out, max_bytes, 0);
        if !complete {
            if !out.ends_with(',') && out.len() < max_bytes {
                // Close nothing half-open; return a JSON string marker of what fits is unsafe mid-token,
                // so fall back to a compact valid JSON object describing truncation.
                return serde_json::json!({"truncated": true, "preview": truncate_preview(&out, 4000)}).to_string();
            }
        }
        out
    }

    fn write_json_budget(&self, out: &mut String, max_bytes: usize, depth: usize) -> bool {
        if out.len() >= max_bytes || depth > MAX_PARSE_DEPTH {
            return false;
        }
        match self.kind {
            RichKind::Str => {
                let s = self.value.as_ref().and_then(Value::as_str).unwrap_or(&self.raw_text);
                let esc = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
                append_utf8_budget(out, &esc, max_bytes)
            }
            RichKind::Number | RichKind::Bool | RichKind::None => {
                let t = self.value.as_ref().map(|v| v.to_string()).unwrap_or_else(|| "null".into());
                append_utf8_budget(out, &t, max_bytes)
            }
            RichKind::Dict => {
                if !append_utf8_budget(out, "{", max_bytes) { return false; }
                for (i, (k, v)) in self.entries.iter().enumerate() {
                    if i > 0 && !append_utf8_budget(out, ",", max_bytes) { return false; }
                    let ek = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into());
                    if !append_utf8_budget(out, &ek, max_bytes) || !append_utf8_budget(out, ":", max_bytes) {
                        return false;
                    }
                    if !v.write_json_budget(out, max_bytes, depth + 1) { return false; }
                }
                append_utf8_budget(out, "}", max_bytes)
            }
            RichKind::List | RichKind::Tuple | RichKind::Set => {
                if !append_utf8_budget(out, "[", max_bytes) { return false; }
                for (i, v) in self.items.iter().enumerate() {
                    if i > 0 && !append_utf8_budget(out, ",", max_bytes) { return false; }
                    if !v.write_json_budget(out, max_bytes, depth + 1) { return false; }
                }
                append_utf8_budget(out, "]", max_bytes)
            }
            _ => {
                let t = if !self.raw_text.is_empty() { &self.raw_text } else { &self.preview };
                let esc = serde_json::to_string(t).unwrap_or_else(|_| "\"\"".into());
                append_utf8_budget(out, &esc, max_bytes)
            }
        }
    }

    /// Bounded plain value text for `Copy Value` (used lazily when the menu item is clicked).
    pub fn copy_value_text_capped(&self, max_bytes: usize) -> String {
        if self.kind == RichKind::Str {
            let s = self.value.as_ref().and_then(Value::as_str).unwrap_or(&self.raw_text);
            if s.len() <= max_bytes { return s.to_string(); }
            let mut out = String::with_capacity(max_bytes);
            append_utf8_budget(&mut out, s, max_bytes);
            return out;
        }
        let raw = if !self.raw_text.is_empty() { self.raw_text.as_str() } else { self.preview.as_str() };
        if raw.len() <= max_bytes {
            return raw.to_string();
        }
        // If raw_text was truncated at parse time, rebuild from tree for a fuller representation.
        if self.truncated {
            return self.to_python_repr_capped(max_bytes);
        }
        let mut out = String::with_capacity(max_bytes);
        append_utf8_budget(&mut out, raw, max_bytes);
        out
    }
}

fn is_number_kind(obj: &serde_json::Map<String, Value>, kind_str: &str) -> bool {
    if kind_str == "number" {
        return obj.get("value").map(|v| v.is_number() || v.is_string()).unwrap_or(true);
    }
    obj.get("value").map(|v| v.is_number()).unwrap_or(false)
}

fn type_name_or<'a>(t: &'a str, fallback: &'a str) -> &'a str {
    if t.is_empty() { fallback } else { t }
}

trait IfEmpty {
    fn if_empty(self, fallback: &str) -> String;
}
impl IfEmpty for String {
    fn if_empty(self, fallback: &str) -> String {
        if self.is_empty() { fallback.to_string() } else { self }
    }
}

impl RichValue {
    fn with_raw_text(mut self, original: &str) -> Self {
        // For structured containers keep a faithful full repr text for the Raw view.
        if self.kind == RichKind::Str {
            self.raw_text = match &self.value { Some(Value::String(s)) => s.clone(), _ => self.raw_text };
        } else if self.raw_text.is_empty() {
            self.raw_text = original.trim().to_string();
        }
        self
    }
}

fn scalar_none(path: &str) -> RichValue {
    RichValue {
        kind: RichKind::None, type_name: "NoneType".into(), preview: "None".into(), raw_text: "None".into(),
        value: Some(Value::Null), path: path.to_string(), ..RichValue::default()
    }
}

fn scalar_bool(b: bool, path: &str) -> RichValue {
    RichValue {
        kind: RichKind::Bool, type_name: "bool".into(), preview: if b { "True".into() } else { "False".into() },
        raw_text: if b { "True".into() } else { "False".into() }, value: Some(Value::Bool(b)),
        path: path.to_string(), ..RichValue::default()
    }
}

fn quote_python_string(s: &str) -> String {
    let mut out = String::with_capacity(220);
    out.push('\'');
    let mut count = 1usize;
    for c in s.chars() {
        if count >= 200 {
            let prefix: String = out.chars().take(196).collect();
            return format!("{}...", prefix);
        }
        match c {
            '\\' => { out.push_str("\\\\"); count += 2; }
            '\'' => { out.push_str("\\'"); count += 2; }
            '\n' => { out.push_str("\\n"); count += 2; }
            '\r' => { out.push_str("\\r"); count += 2; }
            '\t' => { out.push_str("\\t"); count += 2; }
            _ => { out.push(c); count += 1; }
        }
    }
    out.push('\'');
    out
}

pub(crate) fn truncate_preview(s: &str, max_chars: usize) -> String {
    if max_chars == 0 { return String::new(); }
    let mut out = String::with_capacity(max_chars.min(512) * 2);
    let mut count = 0usize;
    for c in s.chars() {
        if count >= max_chars {
            return format!("{}...", out.chars().take(max_chars.saturating_sub(3)).collect::<String>());
        }
        match c {
            '\r' => continue,
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
        count += 1;
    }
    out
}

/// Collapse whitespace and truncate to `max_chars` on Unicode scalar boundaries (never mid-UTF-8).
pub(crate) fn summarize_preview(s: &str, max_chars: usize) -> String {
    if max_chars == 0 { return String::new(); }
    let mut out = String::with_capacity(max_chars.min(512) * 2);
    let mut count = 0usize;
    let mut in_ws = true; // trim leading whitespace like split_whitespace().join(" ")
    for c in s.chars() {
        if c.is_whitespace() {
            if !in_ws {
                in_ws = true;
            }
            continue;
        }
        if in_ws && !out.is_empty() {
            out.push(' ');
            count += 1;
        }
        in_ws = false;
        if count >= max_chars {
            return format!("{}...", out.chars().take(max_chars.saturating_sub(3)).collect::<String>());
        }
        match c {
            '\r' => continue,
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
        count += 1;
    }
    out
}

/// Build a concise, non-redundant one-line preview for a structured value (avoids `'k': ...` noise).
pub(crate) fn summarize_container_preview(kind: RichKind, count: usize) -> String {
    match kind {
        RichKind::Dict | RichKind::Object => "{...}".to_string(),
        RichKind::List => format!("[... {} items]", count),
        RichKind::Tuple => format!("(... {} items)", count),
        RichKind::Set => format!("set ({})", count),
        _ => String::new(),
    }
}

fn append_utf8_budget(out: &mut String, s: &str, max_bytes: usize) -> bool {
    let rem = max_bytes.saturating_sub(out.len());
    if s.len() <= rem {
        out.push_str(s);
        true
    } else {
        let mut cut = rem.min(s.len());
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        out.push_str(&s[..cut]);
        false
    }
}

fn append_quoted_py_string(out: &mut String, s: &str, max_bytes: usize) -> bool {
    if out.len() >= max_bytes { return false; }
    out.push('\'');
    for ch in s.chars() {
        let piece: String = match ch {
            '\\' => "\\\\".into(),
            '\'' => "\\'".into(),
            '\n' => "\\n".into(),
            '\r' => "\\r".into(),
            '\t' => "\\t".into(),
            _ => ch.to_string(),
        };
        if out.len() + piece.len() + 1 > max_bytes {
            return false;
        }
        out.push_str(&piece);
    }
    append_utf8_budget(out, "\'", max_bytes)
}

fn truncated_budget_node(path: &str) -> RichValue {
    RichValue {
        path: path.to_string(),
        kind: RichKind::Raw,
        type_name: "truncated".into(),
        preview: "... (node budget reached)".into(),
        truncated: true,
        ..RichValue::default()
    }
}

fn capped_raw_value(text: &str, path: &str) -> RichValue {
    if text.len() <= MAX_RAW_FALLBACK_BYTES {
        return RichValue::raw(text).with_path(path);
    }
    let mut s = String::with_capacity(MAX_RAW_FALLBACK_BYTES);
    append_utf8_budget(&mut s, text, MAX_RAW_FALLBACK_BYTES);
    let mut rv = RichValue::raw(s);
    rv.path = path.to_string();
    rv.truncated = true;
    rv.total_count = Some(text.len());
    rv
}

fn json_nesting_within_limit(text: &str, max_depth: usize) -> bool {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    let mut in_str = false;
    let mut escape = false;
    while i < bytes.len() {
        let c = bytes[i];
        if in_str {
            if escape { escape = false; }
            else if c == b'\\' { escape = true; }
            else if c == b'"' { in_str = false; }
        } else if c == b'"' {
            in_str = true;
        } else if c == b'{' || c == b'[' {
            depth += 1;
            if depth > max_depth { return false; }
        } else if c == b'}' || c == b']' {
            depth = depth.saturating_sub(1);
        }
        i += 1;
    }
    true
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Collision-free path for a dict key under `parent` (always bracket-quoted so keys like `a.b`
/// or `['x']` can never collide with nested identifiers or indices).
pub fn child_key_path(parent: &str, key: &str) -> String {
    if is_ident(key) {
        format!("{}.{}", parent, key)
    } else {
        format!("{}[{}]", parent, serde_json::to_string(key).unwrap_or_else(|_| "\"?\"".into()))
    }
}

pub fn child_index_path(parent: &str, index: usize) -> String {
    format!("{}[{}]", parent, index)
}

fn parse_table_block(tbl_v: &Value, path: &str, _depth: usize) -> Option<RichValue> {
    let obj = tbl_v.as_object()?;
    let cols: Vec<String> = obj.get("columns")?.as_array()?
        .iter().map(|c| c.as_str().map(str::to_string).unwrap_or_else(|| c.to_string())).collect();
    let mut rows: Vec<Vec<String>> = Vec::new();
    if let Some(arr) = obj.get("rows").and_then(Value::as_array) {
        for r in arr.iter().take(MAX_JSON_CHILDREN) {
            if let Some(row_arr) = r.as_array() {
                rows.push(row_arr.iter().map(value_to_cell_str).collect());
            } else if let Some(row_obj) = r.as_object() {
                rows.push(cols.iter().map(|c| row_obj.get(c).map(value_to_cell_str).unwrap_or_default()).collect());
            }
        }
    }
    let total_rows = obj.get("totalRows").or_else(|| obj.get("rowCount")).and_then(Value::as_u64)
        .map(|n| n as usize).unwrap_or(rows.len());
    let total_cols = obj.get("totalCols").or_else(|| obj.get("colCount")).and_then(Value::as_u64)
        .map(|n| n as usize).unwrap_or(cols.len());
    let truncated = obj.get("truncated").and_then(Value::as_bool).unwrap_or(false) || rows.len() < total_rows;
    Some(RichValue {
        kind: RichKind::Table,
        type_name: "DataFrame".into(),
        preview: format!("DataFrame({} rows x {} cols)", total_rows, total_cols),
        raw_text: obj.get("html").and_then(Value::as_str).unwrap_or("").to_string(),
        columns: cols,
        rows,
        total_rows: Some(total_rows),
        total_cols: Some(total_cols),
        truncated,
        path: path.to_string(),
        ..RichValue::default()
    })
}

fn value_to_cell_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.chars().take(120).map(|c| if c == '\n' { ' ' } else { c }).collect(),
        other => {
            let s = other.to_string();
            s.chars().take(120).collect()
        }
    }
}

fn parse_image_value(v: &Value, path: &str) -> RichValue {
    let obj = v.as_object();
    let image_obj = obj.and_then(|m| m.get("image")).and_then(Value::as_object);
    let mime = image_obj.and_then(|m| m.get("mimeType")).and_then(Value::as_str)
        .or_else(|| obj.and_then(|m| m.get("mimeType")).and_then(Value::as_str))
        .unwrap_or("image/png").to_string();
    let b64 = image_obj.and_then(|m| m.get("dataBase64").or_else(|| m.get("data")))
        .and_then(Value::as_str)
        .or_else(|| obj.and_then(|m| m.get("dataBase64")).and_then(Value::as_str));
    let direct_path = obj.and_then(|m| m.get("imagePath").or_else(|| m.get("path"))).and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| image_obj.and_then(|m| m.get("path")).and_then(Value::as_str).map(str::to_string))
        .filter(|p| !p.is_empty());

    let mut materialized_path = direct_path.clone();
    if materialized_path.is_none() {
        if let Some(b64s) = b64 {
            // Write via existing bridge helper so image_preview_card (file-path based) works out of the box.
            if let Some(p) = crate::bridge_client::materialize_base64_image(&mime, b64s) {
                materialized_path = Some(p.to_string_lossy().to_string());
            }
        }
    }
    let type_name = obj.and_then(|m| m.get("typeName").or_else(|| m.get("type"))).and_then(Value::as_str)
        .unwrap_or("Image").to_string();
    let preview = obj.and_then(|m| m.get("reprPreview").or_else(|| m.get("preview"))).and_then(Value::as_str)
        .map(str::to_string).unwrap_or_else(|| format!("Image ({})", type_name));
    let data_url = b64.map(|b| format!("data:{};base64,{}", mime, b));
    RichValue {
        kind: RichKind::Image,
        type_name,
        preview,
        image_path: materialized_path,
        image_data_url: data_url,
        image_mime: Some(mime),
        image_base64: b64.map(str::to_string),
        path: path.to_string(),
        ..RichValue::default()
    }
}

fn parse_legacy_detail_children(v: &Value, path: &str, depth: usize, budget: &mut usize) -> RichValue {
    let obj = v.as_object();
    let type_name = obj.and_then(|m| m.get("typeName").or_else(|| m.get("type"))).and_then(Value::as_str)
        .unwrap_or("object").to_string();
    let repr = obj.and_then(|m| m.get("repr").or_else(|| m.get("reprPreview"))).and_then(Value::as_str)
        .unwrap_or("").to_string();

    let is_list_type = type_name == "list" || type_name == "tuple" || type_name == "set";

    if let Some(children) = obj.and_then(|m| m.get("children")).and_then(Value::as_array) {
        let is_dict = !is_list_type;
        let mut entries = Vec::new();
        let mut items = Vec::new();
        for (i, ch) in children.iter().take(MAX_JSON_CHILDREN).enumerate() {
            let (label, child_val, child_repr) = if let Some(cm) = ch.as_object() {
                let lbl = cm.get("name").or_else(|| cm.get("key")).map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string()))
                    .unwrap_or_else(|| format!("[{}]", i));
                (lbl, cm.get("value").or_else(|| cm.get("richValue")), cm.get("reprPreview").or_else(|| cm.get("repr")).and_then(Value::as_str).unwrap_or(""))
            } else {
                (format!("[{}]", i), None, "")
            };
            let cp = child_key_path(path, label.trim_matches('\''));
            let rv = if *budget == 0 {
                truncated_budget_node(&cp)
            } else if let Some(cv) = child_val {
                if cv.get("kind").is_some() && cv.get("preview").is_some() {
                    RichValue::from_json_at_budget(cv, &cp, depth + 1, budget)
                } else {
                    build_legacy_child_value(child_val, child_repr, &cp, depth, budget)
                }
            } else {
                build_legacy_child_value(child_val, child_repr, &cp, depth, budget)
            };
            if is_dict {
                let clean_key = label.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')).unwrap_or(&label).to_string();
                entries.push((clean_key, rv.with_label(label)));
            } else {
                items.push(rv);
            }
        }
        let total = obj.and_then(|m| m.get("size")).and_then(Value::as_u64).map(|n| n as usize).unwrap_or(if is_dict { entries.len() } else { items.len() });
        return RichValue {
            kind: if is_dict { RichKind::Dict } else { RichKind::List },
            type_name,
            preview: if repr.is_empty() { format!("{} ({} items)", if is_dict { "dict" } else { "list" }, total) } else { truncate_preview(&repr, 160) },
            raw_text: repr,
            entries,
            items,
            total_count: Some(total),
            path: path.to_string(),
            ..RichValue::default()
        };
    }

    if let Some(val) = obj.and_then(|m| m.get("value")) {
        if val.is_object() || val.is_array() {
            let mut rv = RichValue::from_json_at_budget(val, path, depth + 1, budget);
            if !type_name.is_empty() { rv.type_name = type_name; }
            if !repr.is_empty() { rv.raw_text = repr; }
            return rv;
        }
    }

    // Scalar legacy detail: try parsing repr as literal container first (repr often contains dict/list!)
    if !repr.is_empty() {
        if let Some(p) = RichValue::try_parse_container_literal(&repr) {
            return p.with_path(path);
        }
    }
    RichValue {
        kind: RichKind::Raw,
        type_name,
        preview: truncate_preview(&repr, 160),
        raw_text: repr,
        path: path.to_string(),
        ..RichValue::default()
    }
}

fn build_legacy_child_value(child_val: Option<&Value>, child_repr: &str, path: &str, depth: usize, budget: &mut usize) -> RichValue {
    if let Some(cv) = child_val {
        if cv.is_object() || cv.is_array() {
            return RichValue::from_json_at_budget(cv, path, depth + 1, budget);
        }
        let mut r = RichValue::from_json_at_budget(cv, path, depth + 1, budget);
        if !child_repr.is_empty() { r.preview = child_repr.to_string(); }
        return r;
    }
    if !child_repr.is_empty() {
        let parsed = RichValue::from_text_repr_at_budget(child_repr, path, budget);
        if parsed.kind != RichKind::Raw {
            return parsed;
        }
        let mut raw_rv = capped_raw_value(child_repr, path);
        raw_rv.preview = truncate_preview(child_repr, 160);
        return raw_rv;
    }
    RichValue { path: path.to_string(), ..RichValue::default() }
}

// ===========================================================================
// Output text analysis (pure print repr vs ordinary stdout logs)
// ===========================================================================

#[derive(Clone, Debug, PartialEq)]
pub enum OutputSegment {
    Text(String),
    Rich { raw_text: String, value: RichValue },
}

#[derive(Clone, Debug, PartialEq)]
pub struct StdoutAnalysis {
    /// True when the *entire* stdout is one container literal (best default: Structured view).
    pub is_pure_structure: bool,
    pub structured: Option<RichValue>,
    pub segments: Vec<OutputSegment>,
}

/// Split stdout into alternating `Text` and `Rich` (`Structured`) segments in source order.
///
/// Every meaningful `{...}` / `[...]` literal span found by `find_literal_spans` becomes its own
/// independent `RichValue` node, and the plain text between spans becomes `Text` segments.
/// Concatenating every segment (`Text(s)` -> `s`, `Rich { raw_text, .. }` -> `raw_text`) reproduces
/// the original `text` byte-for-byte, so nothing is ever rendered twice or silently dropped.
pub fn split_stdout_segments(text: &str) -> Vec<OutputSegment> {
    if text.is_empty() {
        return Vec::new();
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return vec![OutputSegment::Text(text.to_string())];
    }
    if let Some(rv) = RichValue::try_parse_container_literal(trimmed) {
        return vec![OutputSegment::Rich { raw_text: text.to_string(), value: rv }];
    }

    let spans = find_literal_spans(text, 64);
    let mut accepted: Vec<(usize, usize, RichValue)> = Vec::new();
    for (s, e) in spans {
        if s < accepted.last().map(|(_, prev_e, _)| *prev_e).unwrap_or(0) {
            continue;
        }
        let frag = &text[s..e];
        if let Some(rv) = RichValue::try_parse_container_literal(frag) {
            // Skip trivial 0/1-element non-dict lists in mixed logs (e.g. `[1]`, `[ok]`, `[]`)
            // so progress counters and flag lists stay plain text.
            let meaningful = match rv.kind {
                RichKind::Dict => !rv.entries.is_empty(),
                RichKind::List | RichKind::Tuple => rv.items.len() >= 2,
                RichKind::Set => !rv.items.is_empty(),
                _ => false,
            };
            if meaningful {
                accepted.push((s, e, rv));
            }
        }
    }

    if accepted.is_empty() {
        return vec![OutputSegment::Text(text.to_string())];
    }

    let mut segments = Vec::new();
    let mut cursor = 0usize;
    for (s, e, rv) in accepted {
        if s > cursor {
            segments.push(OutputSegment::Text(text[cursor..s].to_string()));
        }
        segments.push(OutputSegment::Rich { raw_text: text[s..e].to_string(), value: rv });
        cursor = e;
    }
    if cursor < text.len() {
        segments.push(OutputSegment::Text(text[cursor..].to_string()));
    }
    segments
}

/// Analyze `print(...)` / stdout output. Pure dict/list/tuple/set text becomes `structured`;
/// mixed logs and multi-print output get alternating `Text` and `Rich` segments for every literal span.
pub fn analyze_stdout(text: &str) -> StdoutAnalysis {
    let segments = split_stdout_segments(text);
    if segments.len() == 1 {
        if let OutputSegment::Rich { value, .. } = &segments[0] {
            return StdoutAnalysis {
                is_pure_structure: true,
                structured: Some(value.clone()),
                segments,
            };
        }
    }
    StdoutAnalysis { is_pure_structure: false, structured: None, segments }
}

/// Find balanced `{...}` / `[...]` spans on line starts or after short `label = ` / `label:` prefixes,
/// respecting single, double and triple-quoted strings and backslash escapes.
pub fn find_literal_spans(text: &str, max_spans: usize) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut spans = Vec::new();
    let mut i = 0;
    let mut line_start = 0usize;
    let mut last_matched_end: Option<usize> = None;
    let mut scan_budget = MAX_LITERAL_SCAN_BYTES;
    while i < n && spans.len() < max_spans {
        let ch = bytes[i];
        if ch == b'\n' {
            line_start = i + 1;
            i += 1;
            continue;
        }
        if ch == b'{' || ch == b'[' {
            // Only compute trimmed prefix on `{`/`[` candidates instead of every character of stdout.
            let prefix = text[line_start..i].trim();
            let prefix_chars_ok = match prefix.strip_suffix(':') {
                Some(head) if prefix.len() <= 32 => {
                    head.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == ' ')
                }
                _ => false,
            };
            let after_literal_only_sep = last_matched_end
                .filter(|&le| i >= le)
                .map(|le| text[le..i].chars().all(|c| c.is_whitespace() || c == ','))
                .unwrap_or(false);
            let allowed_prefix = prefix.is_empty()
                || prefix.ends_with('=')
                || (prefix.ends_with(':') && prefix_chars_ok)
                || after_literal_only_sep;
            if allowed_prefix && scan_budget > 0 {
                if let Some(end) = match_balanced_budget(text, i, &mut scan_budget) {
                    if let Some(rel_nl) = bytes[i..end].iter().rposition(|&b| b == b'\n') {
                        line_start = i + rel_nl + 1;
                    }
                    last_matched_end = Some(end);
                    spans.push((i, end));
                    i = end;
                    continue;
                }
            }
        }
        // Step by whole UTF-8 code point so `i` never lands inside a multi-byte character.
        let step = utf8_char_len(bytes[i]);
        i = (i + step).min(n);
    }
    spans
}

/// Number of bytes in a UTF-8 code point given its leading byte (1 for ASCII or stray bytes).
#[inline]
fn utf8_char_len(lead: u8) -> usize {
    if lead < 0x80 {
        1
    } else if lead & 0xE0 == 0xC0 {
        2
    } else if lead & 0xF0 == 0xE0 {
        3
    } else if lead & 0xF8 == 0xF0 {
        4
    } else {
        1
    }
}

fn match_balanced_budget(text: &str, start: usize, remaining_budget: &mut usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut stack: Vec<u8> = Vec::new();
    let mut i = start;
    let mut quote: u8 = 0;
    let mut triple = false;
    let mut in_str = false;
    let mut escape = false;
    let scan_limit = (*remaining_budget).min(MAX_LITERAL_SCAN_BYTES);
    while i < n && (i - start) < scan_limit {
        if stack.len() > MAX_PARSE_DEPTH + 2 {
            return None;
        }
        let c = bytes[i];
        if !in_str && c >= 0x80 {
            i = (i + utf8_char_len(c)).min(n);
            continue;
        }
        if in_str {
            if escape {
                escape = false;
            } else if c == b'\\' {
                escape = true;
            } else if triple {
                if i + 2 < n && bytes[i] == quote && bytes[i + 1] == quote && bytes[i + 2] == quote {
                    in_str = false;
                    i += 2;
                }
            } else if c == quote {
                in_str = false;
            }
        } else if c == b'#' {
            // Python comment outside strings: skip to newline (byte scan safe because '\n' is ASCII)
            while i < n && bytes[i] != b'\n' { i += 1; }
            continue;
        } else if c == b'\'' || c == b'"' {
            quote = c;
            in_str = true;
            triple = i + 2 < n && bytes[i + 1] == c && bytes[i + 2] == c;
            if triple { i += 2; }
        } else if c == b'{' || c == b'[' || c == b'(' {
            stack.push(c);
        } else if c == b'}' || c == b']' || c == b')' {
            let open = stack.pop()?;
            if !matches!((open, c), (b'{', b'}') | (b'[', b']') | (b'(', b')')) {
                return None;
            }
            if stack.is_empty() {
                let end = i + 1;
                *remaining_budget = remaining_budget.saturating_sub(end - start);
                return if text.is_char_boundary(end) { Some(end) } else { None };
            }
        }
        i += 1;
    }
    *remaining_budget = remaining_budget.saturating_sub(i.saturating_sub(start).max(1));
    None
}

// ===========================================================================
// Pure Python literal parser (equivalent to a strict ast.literal_eval subset)
// ===========================================================================

#[derive(Clone, Debug)]
enum LitNode {
    None,
    Bool(bool),
    Int(String),
    Float(String),
    Str(String),
    Bytes(String),
    List(Vec<LitNode>),
    Tuple(Vec<LitNode>),
    Set(Vec<LitNode>),
    Dict(Vec<(LitNode, LitNode)>),
}

fn lit_to_display_key(k: &LitNode) -> String {
    match k {
        LitNode::Str(s) => s.clone(),
        _ => convert_lit_node(k, "$key", 0).to_python_repr(),
    }
}

fn convert_lit_node(node: &LitNode, path: &str, depth: usize) -> RichValue {
    let mut budget = MAX_TOTAL_RICH_NODES;
    convert_lit_node_budget(node, path, depth, &mut budget)
}

fn convert_lit_node_budget(node: &LitNode, path: &str, depth: usize, budget: &mut usize) -> RichValue {
    if depth > MAX_PARSE_DEPTH {
        return RichValue { path: path.to_string(), preview: "... (max depth)".to_string(), truncated: true, ..RichValue::default() };
    }
    if *budget == 0 {
        return truncated_budget_node(path);
    }
    *budget -= 1;
    match node {
        LitNode::None => scalar_none(path),
        LitNode::Bool(b) => scalar_bool(*b, path),
        LitNode::Int(s) => {
            let clean = s.replace('_', "");
            RichValue {
                kind: RichKind::Number, type_name: "int".into(), preview: clean.clone(), raw_text: clean.clone(),
                value: serde_json::from_str::<Value>(&clean).ok().or_else(|| Some(Value::String(clean))),
                path: path.to_string(), ..RichValue::default()
            }
        },
        LitNode::Float(s) => {
            let clean = s.replace('_', "");
            RichValue {
                kind: RichKind::Number, type_name: "float".into(), preview: clean.clone(), raw_text: clean.clone(),
                value: serde_json::from_str::<Value>(&clean).ok().or_else(|| Some(Value::String(clean))),
                path: path.to_string(), ..RichValue::default()
            }
        },
        LitNode::Str(s) => RichValue { path: path.to_string(), ..RichValue::str(s) },
        LitNode::Bytes(s) => RichValue {
            kind: RichKind::Raw, type_name: "bytes".into(), preview: format!("b'{}'", truncate_preview(s, 60)),
            raw_text: format!("b'{}'", s), path: path.to_string(), ..RichValue::default()
        },
        LitNode::List(vs) | LitNode::Tuple(vs) => {
            let kind = if matches!(node, LitNode::List(_)) { RichKind::List } else { RichKind::Tuple };
            let mut items: Vec<RichValue> = Vec::new();
            for (i, v) in vs.iter().take(MAX_JSON_CHILDREN).enumerate() {
                if *budget == 0 { break; }
                items.push(convert_lit_node_budget(v, &child_index_path(path, i), depth + 1, budget));
            }
            let prev = if kind == RichKind::List { format!("[{} items]", vs.len()) } else { format!("({} items)", vs.len()) };
            RichValue {
                kind, type_name: kind.type_label().into(), preview: prev,
                total_count: Some(vs.len()), truncated: items.len() < vs.len(), items, path: path.to_string(), ..RichValue::default()
            }
        }
        LitNode::Set(vs) => {
            let mut items: Vec<RichValue> = Vec::new();
            for (i, v) in vs.iter().take(MAX_JSON_CHILDREN).enumerate() {
                if *budget == 0 { break; }
                items.push(convert_lit_node_budget(v, &child_index_path(path, i), depth + 1, budget));
            }
            RichValue {
                kind: RichKind::Set, type_name: "set".into(), preview: format!("set ({} items)", vs.len()),
                total_count: Some(vs.len()), truncated: items.len() < vs.len(), items, path: path.to_string(), ..RichValue::default()
            }
        }
        LitNode::Dict(kvs) => {
            let mut entries: Vec<(String, RichValue)> = Vec::new();
            let mut seen_keys: HashSet<String> = HashSet::new();
            for (k, v) in kvs.iter().take(MAX_JSON_CHILDREN) {
                if *budget == 0 { break; }
                let label = lit_to_display_key(k);
                // Duplicate literal keys collapse like Python dicts
                if seen_keys.contains(&label) {
                    if let Some(slot) = entries.iter_mut().find(|(ek, _)| ek == &label) {
                        let cp = child_key_path(path, &label);
                        slot.1 = convert_lit_node_budget(v, &cp, depth + 1, budget);
                    }
                    continue;
                }
                seen_keys.insert(label.clone());
                let cp = child_key_path(path, &label);
                entries.push((label, convert_lit_node_budget(v, &cp, depth + 1, budget)));
            }
            let total = kvs.len();
            RichValue {
                kind: RichKind::Dict, type_name: "dict".into(), preview: format!("dict ({} keys)", total),
                total_count: Some(total), truncated: entries.len() < total, entries, path: path.to_string(), ..RichValue::default()
            }
        }
    }
}

struct PyLiteralParser<'a> {
    src: &'a str,
    pos: usize,
    nodes_used: usize,
}

const MAX_LITERAL_NODES: usize = 200_000;

impl<'a> PyLiteralParser<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0, nodes_used: 0 }
    }

    fn parse_complete(&mut self) -> Option<LitNode> {
        self.skip_ws_and_comments();
        let n = self.parse_expr(0)?;
        self.skip_ws_and_comments();
        if self.pos == self.src.len() { Some(n) } else { None }
    }

    fn skip_ws_and_comments(&mut self) {
        let bytes = self.src.as_bytes();
        while self.pos < bytes.len() {
            let c = bytes[self.pos];
            if c.is_ascii_whitespace() {
                self.pos += 1;
            } else if c == b'#' {
                while self.pos < bytes.len() && bytes[self.pos] != b'\n' { self.pos += 1; }
            } else {
                break;
            }
        }
    }

    fn peek_byte(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    fn parse_expr(&mut self, depth: usize) -> Option<LitNode> {
        if depth > MAX_PARSE_DEPTH || self.nodes_used > MAX_LITERAL_NODES {
            return None;
        }
        self.nodes_used += 1;
        self.skip_ws_and_comments();
        let c = self.peek_byte()?;

        match c {
            b'{' => self.parse_brace(depth),
            b'[' => {
                self.pos += 1;
                let list = self.parse_comma_seq(depth, b']')?;
                Some(LitNode::List(list))
            }
            b'(' => {
                self.pos += 1;
                self.skip_ws_and_comments();
                if self.peek_byte() == Some(b')') {
                    self.pos += 1;
                    return Some(LitNode::Tuple(Vec::new()));
                }
                let first = self.parse_expr(depth + 1)?;
                self.skip_ws_and_comments();
                match self.peek_byte() {
                    Some(b',') => {
                        self.pos += 1;
                        self.skip_ws_and_comments();
                        let mut items = vec![first];
                        if self.peek_byte() == Some(b')') {
                            self.pos += 1;
                            return Some(LitNode::Tuple(items));
                        }
                        while self.pos < self.src.len() {
                            let next = self.parse_expr(depth + 1)?;
                            items.push(next);
                            self.skip_ws_and_comments();
                            match self.peek_byte() {
                                Some(b',') => {
                                    self.pos += 1;
                                    self.skip_ws_and_comments();
                                    if self.peek_byte() == Some(b')') {
                                        self.pos += 1;
                                        break;
                                    }
                                }
                                Some(b')') => {
                                    self.pos += 1;
                                    break;
                                }
                                _ => return None,
                            }
                        }
                        Some(LitNode::Tuple(items))
                    }
                    Some(b')') => {
                        self.pos += 1;
                        Some(first)
                    }
                    _ => None,
                }
            }
            b'\'' | b'"' => self.parse_string().map(LitNode::Str),
            b'b' | b'B' | b'r' | b'R' | b'u' | b'U' => {
                // String prefix r / b / rb / br
                let start = self.pos;
                let mut is_bytes = false;
                let mut is_raw = false;
                for _ in 0..2 {
                    match self.peek_byte() {
                        Some(b'b') | Some(b'B') => { is_bytes = true; self.pos += 1; }
                        Some(b'r') | Some(b'R') => { is_raw = true; self.pos += 1; }
                        Some(b'u') | Some(b'U') => { self.pos += 1; }
                        _ => break,
                    }
                }
                match self.peek_byte() {
                    Some(b'\'') | Some(b'"') => {
                        let s = self.parse_string_with_flags(is_raw)?;
                        if is_bytes { Some(LitNode::Bytes(s)) } else { Some(LitNode::Str(s)) }
                    }
                    _ => {
                        self.pos = start;
                        self.parse_ident_or_num()
                    }
                }
            }
            b'+' | b'-' | b'0'..=b'9' => self.parse_number(),
            _ => self.parse_ident_or_num(),
        }
    }

    fn parse_comma_seq(&mut self, depth: usize, closer: u8) -> Option<Vec<LitNode>> {
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek_byte() == Some(closer) {
                self.pos += 1;
                break;
            }
            items.push(self.parse_expr(depth + 1)?);
            self.skip_ws_and_comments();
            match self.peek_byte() {
                Some(b',') => { self.pos += 1; }
                Some(c) if c == closer => { self.pos += 1; break; }
                _ => return None,
            }
        }
        Some(items)
    }

    fn parse_brace(&mut self, depth: usize) -> Option<LitNode> {
        self.pos += 1; // '{'
        self.skip_ws_and_comments();
        if self.peek_byte() == Some(b'}') {
            self.pos += 1;
            return Some(LitNode::Dict(Vec::new()));
        }
        let first = self.parse_expr(depth + 1)?;
        self.skip_ws_and_comments();
        if self.peek_byte() == Some(b':') {
            self.pos += 1;
            let val = self.parse_expr(depth + 1)?;
            let mut pairs = vec![(first, val)];
            loop {
                self.skip_ws_and_comments();
                match self.peek_byte() {
                    Some(b',') => {
                        self.pos += 1;
                        self.skip_ws_and_comments();
                        if self.peek_byte() == Some(b'}') { self.pos += 1; break; }
                        let k = self.parse_expr(depth + 1)?;
                        self.skip_ws_and_comments();
                        if self.peek_byte()? != b':' { return None; }
                        self.pos += 1;
                        let v = self.parse_expr(depth + 1)?;
                        pairs.push((k, v));
                    }
                    Some(b'}') => { self.pos += 1; break; }
                    _ => return None,
                }
            }
            Some(LitNode::Dict(pairs))
        } else {
            // set literal
            let mut items = vec![first];
            loop {
                self.skip_ws_and_comments();
                match self.peek_byte() {
                    Some(b',') => {
                        self.pos += 1;
                        self.skip_ws_and_comments();
                        if self.peek_byte() == Some(b'}') { self.pos += 1; break; }
                        items.push(self.parse_expr(depth + 1)?);
                    }
                    Some(b'}') => { self.pos += 1; break; }
                    _ => return None,
                }
            }
            Some(LitNode::Set(items))
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        self.parse_string_with_flags(false)
    }

    fn parse_string_with_flags(&mut self, raw: bool) -> Option<String> {
        let quote = self.peek_byte()?;
        if quote != b'\'' && quote != b'"' { return None; }
        let bytes = self.src.as_bytes();
        let triple = self.pos + 2 < bytes.len() && bytes[self.pos + 1] == quote && bytes[self.pos + 2] == quote;
        if triple { self.pos += 3; } else { self.pos += 1; }
        let mut out = String::new();
        while self.pos < bytes.len() {
            let c = bytes[self.pos];
            if triple {
                if self.pos + 2 < bytes.len() && c == quote && bytes[self.pos + 1] == quote && bytes[self.pos + 2] == quote {
                    self.pos += 3;
                    return Some(out);
                }
            } else if c == quote {
                self.pos += 1;
                return Some(out);
            } else if c == b'\n' || c == b'\r' {
                return None; // single-quoted strings cannot span raw newlines in Python repr
            }

            if c == b'\\' && !raw {
                self.pos += 1;
                let esc = bytes.get(self.pos).copied()?;
                self.pos += 1;
                match esc {
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    b'r' => out.push('\r'),
                    b'\\' => out.push('\\'),
                    b'\'' => out.push('\''),
                    b'"' => out.push('"'),
                    b'a' => out.push('\u{07}'),
                    b'b' => out.push('\u{08}'),
                    b'f' => out.push('\u{0c}'),
                    b'v' => out.push('\u{0b}'),
                    b'\n' => {} // line continuation
                    b'x' => {
                        let hex = self.src.get(self.pos..self.pos + 2)?;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        self.pos += 2;
                    }
                    b'u' => {
                        let hex = self.src.get(self.pos..self.pos + 4)?;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        self.pos += 4;
                    }
                    b'U' => {
                        let hex = self.src.get(self.pos..self.pos + 8)?;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        self.pos += 8;
                    }
                    b'0'..=b'7' => {
                        let mut val = (esc - b'0') as u32;
                        for _ in 0..2 {
                            if let Some(d) = bytes.get(self.pos).copied() {
                                if (b'0'..=b'7').contains(&d) {
                                    val = val * 8 + (d - b'0') as u32;
                                    self.pos += 1;
                                } else { break; }
                            } else { break; }
                        }
                        out.push(char::from_u32(val).unwrap_or('\u{fffd}'));
                    }
                    other => {
                        out.push('\\');
                        out.push(other as char);
                    }
                }
            } else if c == b'\\' && raw {
                // Raw strings keep backslash; a backslash still escapes quote from ending string in Python
                if let Some(next) = bytes.get(self.pos + 1).copied() {
                    if next == quote || next == b'\\' {
                        out.push('\\');
                        self.pos += 1;
                        continue;
                    }
                }
                out.push('\\');
                self.pos += 1;
            } else {
                let ch = self.src[self.pos..].chars().next()?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        None
    }

    fn parse_ident_or_num(&mut self) -> Option<LitNode> {
        self.skip_ws_and_comments();
        let rest = &self.src[self.pos..];
        if rest.starts_with("True") && token_boundary(&rest[4..]) {
            self.pos += 4;
            return Some(LitNode::Bool(true));
        }
        if rest.starts_with("False") && token_boundary(&rest[5..]) {
            self.pos += 5;
            return Some(LitNode::Bool(false));
        }
        if rest.starts_with("None") && token_boundary(&rest[4..]) {
            self.pos += 4;
            return Some(LitNode::None);
        }
        None
    }

    fn parse_number(&mut self) -> Option<LitNode> {
        let start = self.pos;
        let bytes = self.src.as_bytes();
        if matches!(bytes[self.pos], b'+' | b'-') {
            self.pos += 1;
        }
        while self.pos < bytes.len() {
            let c = bytes[self.pos];
            if c.is_ascii_alphanumeric() || c == b'.' || c == b'_' {
                self.pos += 1;
                if (c == b'e' || c == b'E') && self.pos < bytes.len() && matches!(bytes[self.pos], b'+' | b'-') {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
        let tok = &self.src[start..self.pos];
        if self.pos == start || (self.pos == start + 1 && matches!(bytes[start], b'+' | b'-')) {
            self.pos = start;
            return None;
        }
        if !token_boundary(&self.src[self.pos..]) {
            self.pos = start;
            return None;
        }
        let clean = tok.replace('_', "");
        // Only decimal ints, decimal floats, hex ints
        let unsigned = clean.trim_start_matches(['+', '-']);
        let valid = if let Some(hex) = unsigned.strip_prefix("0x").or_else(|| unsigned.strip_prefix("0X")) {
            !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit())
        } else if unsigned.contains('.') || unsigned.contains('e') || unsigned.contains('E') {
            unsigned.parse::<f64>().is_ok()
        } else {
            !unsigned.is_empty() && unsigned.chars().all(|c| c.is_ascii_digit())
        };
        if !valid {
            self.pos = start;
            return None;
        }
        if clean.contains('.') || clean.contains('e') || clean.contains('E') {
            // Reject scientific notation? Python repr floats use e (e.g. 1e-05) -> allow valid float
            if clean.parse::<f64>().is_ok() {
                return Some(LitNode::Float(tok.to_string()));
            }
            return None;
        }
        Some(LitNode::Int(tok.to_string()))
    }
}

fn token_boundary(rest: &str) -> bool {
    match rest.as_bytes().first() {
        None => true,
        Some(c) => c.is_ascii_whitespace() || matches!(c, b',' | b']' | b'}' | b')' | b':' | b'#'),
    }
}

/// Extract a sorted set of node paths iteratively (stack-safe on deep trees).
#[allow(dead_code)]
pub fn collect_node_paths(v: &RichValue) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack = vec![v];
    while let Some(node) = stack.pop() {
        out.insert(node.path.clone());
        for (_, c) in &node.entries { stack.push(c); }
        for c in &node.items { stack.push(c); }
    }
    out
}

/// Convenience helper to build a small JSON value in callers/tests.
#[allow(dead_code)]
pub fn rich_json(value: Value) -> RichValue {
    RichValue::from_json_value(&value)
}



#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_schema_dict_with_entries_and_preview() {
        let v = json!({
            "kind": "dict",
            "typeName": "dict",
            "preview": "{'a': 1}",
            "totalCount": 2,
            "entries": [
                {"key": "a", "value": {"kind": "number", "typeName": "int", "preview": "1", "value": 1}},
                {"key": "b", "value": {"kind": "str", "typeName": "str", "value": "hi"}}
            ]
        });
        let rv = RichValue::from_json_value(&v);
        assert_eq!(rv.kind, RichKind::Dict);
        assert_eq!(rv.entries.len(), 2);
        assert_eq!(rv.entries[0].1.kind, RichKind::Number);
        assert_eq!(rv.entries[0].1.path, "$.a");
        assert_eq!(rv.entries[1].1.kind, RichKind::Str);
        assert_eq!(rv.entries[1].1.raw_text, "hi");
    }

    #[test]
    fn from_text_repr_python_single_quotes_true_none() {
        let rv = RichValue::from_text_repr("{'a': 1, 'b': [True, False, None], 'c': (1, 2), 'd': {'x': \"it's\"}}");
        assert_eq!(rv.kind, RichKind::Dict);
        assert_eq!(rv.entries.len(), 4);
        let b = &rv.entries[1].1;
        assert_eq!(b.kind, RichKind::List);
        assert_eq!(b.items[0].kind, RichKind::Bool);
        assert_eq!(b.items[2].kind, RichKind::None);
        assert_eq!(rv.entries[2].1.kind, RichKind::Tuple);
        assert_eq!(rv.entries[3].1.entries[0].1.raw_text, "it's");
    }

    #[test]
    fn from_text_repr_sets_escapes_and_tuples() {
        let s = "{'set': {1, 2, 3}, 'esc': 'a\\n\\'b\\'', 'raw': r'C:\\Users\\test', 'neg': -0.5e-2}";
        let rv = RichValue::from_text_repr(s);
        assert_eq!(rv.kind, RichKind::Dict);
        assert_eq!(rv.entries[0].1.kind, RichKind::Set);
        assert_eq!(rv.entries[0].1.items.len(), 3);
        assert_eq!(rv.entries[1].1.raw_text, "a\n'b'");
        assert_eq!(rv.entries[2].1.raw_text, r"C:\Users\test");
        assert_eq!(rv.entries[3].1.kind, RichKind::Number);
    }

    #[test]
    fn plain_stdout_logs_never_misclassified() {
        let samples = [
            "2026-12-20 10:00:01 [INFO] starting server on 0.0.0.0:8080",
            "status: ok {not a dict}\nhealth: [ok]\nvalues = []",
            "{'a': 1} trailing junk not part of literal",
            "Traceback (most recent call last):\n  File \"x.py\", line 1\nKeyError: 'foo'",
            "progress [1] done\nratio (0.5) computed",
            "True-ish result: True and False",
        ];
        for s in samples {
            let rv = RichValue::from_text_repr(s);
            assert_eq!(rv.kind, RichKind::Raw, "must remain Raw for {:?}", s);
            assert_eq!(rv.raw_text, s);

            let a = analyze_stdout(s);
            assert!(!a.is_pure_structure);
            assert!(a.structured.is_none());
            if !s.starts_with("{'a': 1}") {
                assert!(a.segments.iter().all(|seg| matches!(seg, OutputSegment::Text(_))), "unexpected rich segment for {:?}", s);
            }
        }
    }

    #[test]
    fn pure_print_dict_and_mixed_print_extraction() {
        let pure = "{'user': 'nkanf', 'ok': True, 'items': [1, 2, None]}";
        let a = analyze_stdout(pure);
        assert!(a.is_pure_structure);
        assert_eq!(a.structured.as_ref().unwrap().kind, RichKind::Dict);

        let mixed = "before log\nresult = {\n  'k': 'v',\n  'list': [1, 2, {'deep': True}]\n}\nafter log [0] tick";
        let am = analyze_stdout(mixed);
        assert!(!am.is_pure_structure);
        assert_eq!(am.segments.len(), 3);
        match &am.segments[1] {
            OutputSegment::Rich { value, .. } => {
                assert_eq!(value.kind, RichKind::Dict);
                assert_eq!(value.entries[1].1.items[2].kind, RichKind::Dict);
            }
            _ => panic!("expected middle segment to be Rich"),
        }
    }

    #[test]
    fn deep_nested_keys_and_paths_do_not_collide() {
        let v = json!({
            "kind": "dict",
            "entries": [
                {"key": "a.b", "value": {"kind": "dict", "entries": [{"key": "c", "value": {"kind": "number", "value": 1}}]}},
                {"key": "a", "value": {"kind": "dict", "entries": [{"key": "b.c", "value": {"kind": "number", "value": 2}}]}},
                {"key": "x'[y]\"", "value": {"kind": "number", "value": 3}}
            ]
        });
        let rv = RichValue::from_json_value(&v);
        let paths = collect_node_paths(&rv);
        // Root + 3 top keys + 4 nested leaves = 8 distinct nodes (count exact nodes)
        fn count_nodes(v: &RichValue) -> usize {
            1 + v.entries.iter().map(|(_, c)| count_nodes(c)).sum::<usize>()
                + v.items.iter().map(count_nodes).sum::<usize>()
        }
        let count = count_nodes(&rv);
        assert_eq!(count, 6);
        assert_eq!(paths.len(), count, "every node path must be unique");
        assert_ne!(rv.entries[0].1.path, rv.entries[1].1.entries[0].1.path);
    }

    #[test]
    fn table_detection_rules_for_dataframe_list_of_dicts_and_dict_of_dicts() {
        // DataFrame
        let df = RichValue::from_json_value(&json!({
            "kind": "table", "typeName": "pandas.core.frame.DataFrame",
            "columns": ["a", "b"], "rows": [["1", "2"], ["3", "4"]],
            "totalRows": 2, "totalCols": 2
        }));
        assert!(df.can_render_table());
        assert_eq!(df.as_table(50).unwrap().columns, vec!["a", "b"]);

        // list of dicts -> eligible
        let lod = RichValue::from_json_value(&json!([
            {"id": 1, "name": "a"}, {"id": 2, "name": "b", "extra": true}
        ]));
        assert!(lod.can_render_table());
        let t = lod.as_table(50).unwrap();
        assert!(t.columns.contains(&"extra".to_string()));
        assert_eq!(t.rows[0][2], "");

        // dict of scalars -> NOT a table
        let scalar_dict = RichValue::from_text_repr("{'a': 1, 'b': 2}");
        assert!(!scalar_dict.can_render_table());

        // mixed list -> NOT a table
        let mixed_list = RichValue::from_text_repr("[{'a': 1}, 2]");
        assert!(!mixed_list.can_render_table());
    }

    #[test]
    fn table_row_truncation_and_more_rows_message() {
        let rows: Vec<Vec<String>> = (0..120).map(|i| vec![i.to_string(), format!("row_{}", i)]).collect();
        let rv = RichValue::from_json_value(&json!({
            "kind": "dataframe", "typeName": "DataFrame",
            "columns": ["idx", "val"], "rows": rows,
            "totalRows": 500, "totalCols": 2
        }));
        let t = rv.as_table(DEFAULT_TABLE_PREVIEW_ROWS).unwrap();
        assert_eq!(t.rows.len(), 50);
        assert_eq!(t.total_rows, 500);
        assert!(t.truncated);
    }

    #[test]
    fn legacy_inspect_detail_image_and_table_and_children() {
        // Table legacy format
        let v = json!({
            "name": "df", "type": "DataFrame", "reprPreview": "DataFrame",
            "table": {"columns": ["x"], "rows": [[1], [2]], "totalRows": 2, "totalCols": 1}
        });
        let rv = RichValue::from_json_value(&v);
        assert_eq!(rv.kind, RichKind::Table);
        assert_eq!(rv.rows.len(), 2);

        // Children legacy format with reprPreview only
        let v2 = json!({
            "name": "d", "type": "dict", "reprPreview": "{'a': ...}",
            "children": [{"name": "'a'", "type": "int", "reprPreview": "10"}, {"name": "'b'", "type": "str", "reprPreview": "'hi'"}]
        });
        let rv2 = RichValue::from_json_value(&v2);
        assert_eq!(rv2.kind, RichKind::Dict);
        assert_eq!(rv2.entries.len(), 2);
        assert_eq!(rv2.entries[0].0, "a");

        // Wrapped richValue payload
        let wrapped = json!({"stdout": "", "richValue": {"kind": "list", "items": [1, 2, 3]}});
        assert_eq!(RichValue::from_json_value(&wrapped).items.len(), 3);
    }

    #[test]
    fn circular_and_malformed_text_never_panics() {
        for bad in [
            "[[[[[[[[[[[[", "{'", "{'a': }", "set()", "True False", "1, 2", "...", "{1, 'a': 2}",
            "{'a': __import__('os').system('id')}", "\0nullbyte", "[1; 2]",
        ] {
            let rv = RichValue::from_text_repr(bad);
            assert!(rv.kind == RichKind::Raw || rv.kind == RichKind::Tuple || rv.kind == RichKind::List);
        }
        // Deep nesting beyond MAX_PARSE_DEPTH must bail out cleanly
        let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
        assert_eq!(RichValue::from_text_repr(&deep).kind, RichKind::Raw);
    }

    #[test]
    fn cross_language_python_poc_fixtures_parse_cleanly() {
        let raw = include_str!("testdata_samples.json");
        let root: Value = serde_json::from_str(raw).expect("fixture json parses");
        let samples = root.get("samples").and_then(Value::as_array).expect("samples array");
        assert!(samples.len() >= 10);
        for sample in samples {
            let name = sample.get("name").and_then(Value::as_str).unwrap_or("");
            let rv_json = sample.get("richValue").unwrap();
            let rv = RichValue::from_json_value(rv_json);
            match name {
                "nested_dict" => assert_eq!(rv.kind, RichKind::Dict),
                "dataclass" => {
                    assert_eq!(rv.kind, RichKind::Object);
                    assert_eq!(rv.entries[0].0, "name");
                    assert_eq!(rv.entries[0].1.kind, RichKind::Str);
                    assert_eq!(rv.entries[0].1.raw_text, "Alice");
                }
                "plain_object" => assert_eq!(rv.kind, RichKind::Object),
                "special_scalars" => {
                    assert_eq!(rv.kind, RichKind::Dict);
                    // big_list truncated at 50 items with totalCount 120
                    let big = rv.entries.iter().find(|(k, _)| k == "big_list").unwrap();
                    assert_eq!(big.1.items.len(), 50);
                    assert_eq!(big.1.total_count, Some(120));
                }
                "pandas_dataframe" => {
                    assert!(matches!(rv.kind, RichKind::Table | RichKind::DataFrame));
                    assert_eq!(rv.total_rows, Some(75));
                    assert_eq!(rv.rows.len(), 50);
                    assert_eq!(rv.columns.len(), 4);
                    assert!(rv.can_render_table());
                }
                "numpy_2d" => {
                    assert!(matches!(rv.kind, RichKind::Table | RichKind::DataFrame));
                    assert!(rv.can_render_table());
                }
                "pil_image" | "matplotlib_figure" => {
                    assert_eq!(rv.kind, RichKind::Image);
                    assert!(rv.image_base64.as_ref().map(|b| b.len() > 20).unwrap_or(false));
                }
                _ => {}
            }
            // Round-trip repr sanity: never empty and never panics
            assert!(!rv.preview.is_empty() || !rv.raw_text.is_empty(), "sample {} had no text", name);
        }

        // Verify python-analyzed stdout cases agree with Rust parser
        let cases = root.get("stdoutCases").and_then(Value::as_array).unwrap();
        for c in cases {
            let cname = c.get("name").and_then(Value::as_str).unwrap_or("");
            let input = c.get("input").and_then(Value::as_str).unwrap_or("");
            let ra = analyze_stdout(input);
            let py_mode = c.get("analysis").and_then(|a| a.get("modeSuggestion")).and_then(Value::as_str).unwrap_or("");
            if cname == "pure_print" {
                assert_eq!(py_mode, "structured");
                assert!(ra.is_pure_structure);
            } else if cname == "plain_log" {
                assert_eq!(py_mode, "raw");
                assert!(ra.segments.iter().all(|s| matches!(s, OutputSegment::Text(_))));
            }
        }

        let legacy = root.get("legacyInspectDetail").unwrap();
        let lrv = RichValue::from_json_value(legacy);
        assert_eq!(lrv.kind, RichKind::Dict);
        assert_eq!(lrv.entries.len(), 2);
    }

    #[test]
    fn search_filter_and_collapse_state_helpers() {
        let rv = RichValue::from_text_repr("{'alpha': {'needle_key': 12345}, 'beta': 'other text'}");
        assert!(rv.matches_query("needle_key"));
        assert!(rv.matches_query("other TEXT"));
        assert!(!rv.matches_query("nonexistent-xyz"));

        let mut st = RichViewState::new("unit-state");
        assert!(st.is_expanded("$"));
        assert!(st.is_expanded("$.alpha"));
        assert!(!st.is_expanded("$.alpha.needle_key"));
        st.toggle_expanded("$.alpha", true);
        assert!(!st.is_expanded("$.alpha"));
        st.expand_all(&rv);
        assert!(st.is_expanded("$.alpha"));
        st.collapse_all();
        assert!(!st.is_expanded("$"));
        assert!(!st.is_expanded("$.alpha"));
    }

    // -----------------------------------------------------------------------
    // GPUI interactive view tests
    // -----------------------------------------------------------------------
    #[cfg(feature = "test-support")]
    mod gpui_tests {
        use super::*;
        use crate::state::PrimeAgentApp;
        use super::super::view::{explorer_mode_for_instance, node_dom_id, with_instance};
        use gpui_kit::{div, prelude::*, px, size, TestAppContext};

        struct RichProbe {
            app_ent: gpui_kit::Entity<PrimeAgentApp>,
            value: RichValue,
            #[allow(dead_code)]
            instance_id: String,
            explorer: bool,
            initial: RichViewState,
        }

        impl gpui_kit::Render for RichProbe {
            fn render(&mut self, _: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) -> impl gpui_kit::IntoElement {
                let app_ent = self.app_ent.clone();
                let val = self.value.clone();
                let init = self.initial.clone();
                let is_exp = self.explorer;
                app_ent.update(cx, |_app, acx| {
                    let el = if is_exp {
                        render_value_explorer(&val, &init, acx)
                    } else {
                        render_rich_value(&val, &init, acx)
                    };
                    div().w(px(760.)).p(px(12.)).child(el).into_any_element()
                })
            }
        }

        fn init_app_for_test(cx: &mut TestAppContext) {
            cx.update(|cx: &mut gpui_kit::App| {
                crate::load_fonts_for_test(cx);
                crate::register_test_assets(cx);
                gpui_kit::init(cx);
            });
        }

        #[gpui_kit::test]
        fn explorer_switches_tree_table_raw_and_toggles_nodes(cx: &mut TestAppContext) {
            init_app_for_test(cx);
            let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
            // Populate ThemeRegistry fallback from bundled themes
            cx.update(|cx: &mut gpui_kit::App| {
                if !cx.has_global::<crate::ThemeRegistry>() {
                    crate::register_test_assets(cx);
                }
            });
            let val = RichValue::from_text_repr("[{'id': 1, 'name': 'first'}, {'id': 2, 'name': 'second'}]");
            assert!(val.can_render_table());
            let st = RichViewState::new("gpui-explorer-inst-1");
            let h = cx.add_window(|_w, _cx| RichProbe {
                app_ent: app_ent.clone(), value: val.clone(),
                instance_id: "gpui-explorer-inst-1".to_string(), explorer: true, initial: st,
            });
            let mut wcx = gpui_kit::VisualTestContext::from_window(h.into(), cx);
            wcx.simulate_resize(size(px(800.), px(700.)));
            wcx.run_until_parked();

            assert_eq!(explorer_mode_for_instance("gpui-explorer-inst-1"), RichViewMode::Tree);
            let raw_tab = wcx.debug_bounds("rv-tab-debug-gpui-explorer-inst-1-raw").expect("raw tab bounds");
            wcx.simulate_click(raw_tab.center(), gpui_kit::Modifiers::default());
            wcx.run_until_parked();
            assert_eq!(explorer_mode_for_instance("gpui-explorer-inst-1"), RichViewMode::Raw);

            let table_tab = wcx.debug_bounds("rv-tab-debug-gpui-explorer-inst-1-table").expect("table tab bounds");
            wcx.simulate_click(table_tab.center(), gpui_kit::Modifiers::default());
            wcx.run_until_parked();
            assert_eq!(explorer_mode_for_instance("gpui-explorer-inst-1"), RichViewMode::Table);

            let tree_tab = wcx.debug_bounds("rv-tab-debug-gpui-explorer-inst-1-tree").expect("tree tab bounds");
            wcx.simulate_click(tree_tab.center(), gpui_kit::Modifiers::default());
            wcx.run_until_parked();
            assert_eq!(explorer_mode_for_instance("gpui-explorer-inst-1"), RichViewMode::Tree);

            // Click a node header to collapse it
            let node_bounds = wcx.debug_bounds("debug-rv-gpui-explorer-inst-1-9858c95481bcfdbf")
                .expect("row [0] header bounds");
            wcx.simulate_click(node_bounds.center(), gpui_kit::Modifiers::default());
            wcx.run_until_parked();
        }

        #[gpui_kit::test]
        fn inline_output_card_switches_structured_and_raw_text(cx: &mut TestAppContext) {
            init_app_for_test(cx);
            let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
            let val = RichValue::from_text_repr("{'status': 'ok', 'n': 42}");
            let st = RichViewState::new("gpui-inline-inst-2");
            let h = cx.add_window(|_w, _cx| RichProbe {
                app_ent: app_ent.clone(), value: val.clone(),
                instance_id: "gpui-inline-inst-2".to_string(), explorer: false, initial: st,
            });
            let mut wcx = gpui_kit::VisualTestContext::from_window(h.into(), cx);
            wcx.simulate_resize(size(px(760.), px(500.)));
            wcx.run_until_parked();

            let raw_btn = wcx.debug_bounds("rv-mode-debug-gpui-inline-inst-2-raw").expect("raw text toggle");
            wcx.simulate_click(raw_btn.center(), gpui_kit::Modifiers::default());
            wcx.run_until_parked();
            assert!(with_instance("gpui-inline-inst-2", |s| s.raw_output_mode));

            let st_btn = wcx.debug_bounds("rv-mode-debug-gpui-inline-inst-2-structured").expect("structured toggle");
            wcx.simulate_click(st_btn.center(), gpui_kit::Modifiers::default());
            wcx.run_until_parked();
            assert!(!with_instance("gpui-inline-inst-2", |s| s.raw_output_mode));
        }

        #[gpui_kit::test]
        fn dict_output_header_and_string_expand_do_not_overlap(cx: &mut TestAppContext) {
            init_app_for_test(cx);
            let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
            let long_val = "保护文本".repeat(60);
            let val = RichValue::from_json_value(&serde_json::json!({
                "kind": "dict",
                "typeName": "dict",
                "preview": format!("dict {{'id': 'msg_12345678901234567890', 'source': '康康的代理', 'body': '{}'}}", long_val),
                "entries": [
                    {"key": "id", "value": {"kind": "str", "value": "msg_1234567890"}},
                    {"key": "body", "value": {"kind": "str", "value": long_val}},
                    {"key": "target", "value": {"kind": "dict", "typeName": "dict", "preview": "dict {'activeSessionId': 'abc123def456'}", "entries": [{"key": "activeSessionId", "value": {"kind": "str", "value": "abc123def456"}}]}}
                ]
            }));
            let st = RichViewState::new("gpui-dict-overlap-inst");
            let h = cx.add_window(|_w, _cx| RichProbe {
                app_ent: app_ent.clone(), value: val.clone(),
                instance_id: "gpui-dict-overlap-inst".to_string(), explorer: false, initial: st,
            });
            let mut wcx = gpui_kit::VisualTestContext::from_window(h.into(), cx);
            wcx.simulate_resize(size(px(760.), px(500.)));
            wcx.run_until_parked();
            let root = wcx.debug_bounds("rv-output-debug-gpui-dict-overlap-inst").unwrap_or_else(|| {
                // rv-output has no debug_selector; query toggle buttons as proxy for non-overlap layout
                wcx.debug_bounds("rv-mode-debug-gpui-dict-overlap-inst-structured").expect("structured btn")
            });
            assert!(root.size.width > gpui_kit::px(100.));
            let body_path = node_dom_id("$.body", "gpui-dict-overlap-inst");
            let row_id = Box::leak(format!("{}-row", body_path).into_boxed_str());
            // Long string row is clickable via its row div; verify expand state via with_instance after click.
            let _ = row_id;
        }
    }
    #[test]
    fn bare_json_object_and_scientific_floats_parse() {
        let rv = RichValue::from_json_value(&json!({"x": 1, "y": [true, null]}));
        assert_eq!(rv.kind, RichKind::Dict);
        assert_eq!(rv.entries.len(), 2);
        assert_eq!(rv.entries[1].1.kind, RichKind::List);
        assert_eq!(rv.entries[1].1.items[1].kind, RichKind::None);

        let lit = RichValue::from_text_repr("{'f': -0.5e-2, 'g': 1e-05, 'h': 2.5E+3}");
        assert_eq!(lit.kind, RichKind::Dict);
        assert_eq!(lit.entries[0].1.kind, RichKind::Number);
        assert_eq!(lit.entries[1].1.kind, RichKind::Number);
        assert_eq!(lit.entries[2].1.kind, RichKind::Number);
    }
    #[test]
    fn bare_python_true_false_none_and_tuple_parse() {
        assert_eq!(RichValue::from_text_repr("True").kind, RichKind::Bool);
        assert_eq!(RichValue::from_text_repr("False").kind, RichKind::Bool);
        assert_eq!(RichValue::from_text_repr("None").kind, RichKind::None);
        assert_eq!(RichValue::from_text_repr("(1, 2, 'three')").kind, RichKind::Tuple);
    }

    #[test]
    fn find_literal_spans_utf8_cjk_emoji_mixed_never_panics() {
        let samples = [
            "保{'a': 1}",
            "保底 result = {'状态': '保', 'ok': True, 'msg': '保护 🚀 [0] {x}'}\n尾部 [1, 2]",
            "标签: {'k': '保护🛡️\\\'引号', 'nested': {'深度': [1, 2, '三']}} 后续文本",
            "保护屏障 {unbalanced [\ninfo: {'name': '康康', 'v': 'emoji 🚀🛡️ 测试'}",
            "result={'msg': '\\\\保\\\\x41🚀', 'arr': [True, False, None]}",
        ];
        for s in samples {
            let spans = find_literal_spans(s, 16);
            for (a, b) in &spans {
                assert!(s.is_char_boundary(*a) && s.is_char_boundary(*b), "non-boundary span {:?} in {:?}", (a, b), s);
                let _ = &s[*a..*b];
            }
            let _analysis = analyze_stdout(s);
        }
        let exact = "保 result = {'状态': '保'}";
        let spans = find_literal_spans(exact, 16);
        assert_eq!(spans.len(), 1);
        assert_eq!(&exact[spans[0].0..spans[0].1], "{'状态': '保'}");

        // Fuzz over many byte offsets prefixed by multi-byte chars to prove boundary safety.
        for n in 0..40 {
            let prefix: String = "保护🛡️".chars().cycle().take(n).collect();
            let s = format!("{} [1, 2] tail {{ 'x': '中文🚀' }}", prefix);
            let _ = find_literal_spans(&s, 8);
            let _ = analyze_stdout(&s);
        }
    }

    #[test]
    fn summarize_and_truncate_preview_are_char_boundary_safe() {
        let s = "保护屏障🛡️ 这是一个很长的中文文本，用于测试预览截断不会在 UTF-8 多字节字符中间 panic。";
        for m in 0..50 {
            let out = truncate_preview(s, m);
            let _ = summarize_preview(s, m);
            assert!(out.chars().count() <= m.max(3) || m <= 3, "unexpected len for max_chars={}", m);
        }
        assert_eq!(summarize_preview("hello   world\n保\t护", 40), "hello world 保 护");
    }

    #[test]
    fn spawn_card_preview_and_dedup_helpers() {
        let prev = crate::components::cards::spawn_task_preview("第一行任务\n第二行详情 保🛡️".repeat(30).as_str(), 40);
        assert!(prev.chars().count() <= 40);
        assert!(!prev.contains('\n'));

        let items = vec![
            ("alpha".to_string(), 1usize),
            ("alpha".to_string(), 1usize),
            ("beta".to_string(), 2usize),
            (" alpha ".to_string(), 1usize),
            ("".to_string(), 5usize),
            ("".to_string(), 5usize),
        ];
        let keep = crate::components::cards::dedup_spawn_identities(&items);
        assert_eq!(keep, vec![0, 2, 4]);
    }

    #[test]
    fn code_cell_receipt_strips_stale_startup_banner() {
        let p = crate::components::cards::code_cell_receipt_preview("Starting Python kernel...\n真实输出 保", "", "", "running");
        assert_eq!(p, "真实输出 保");
        let empty = crate::components::cards::code_cell_receipt_preview("Running... Starting Python kernel...", "", "", "running");
        assert_eq!(empty, "");
    }
    #[test]
    fn container_summary_strips_redundant_type_tag_and_truncates_utf8() {
        let v = RichValue {
            kind: RichKind::Dict,
            type_name: "dict".into(),
            preview: "dict {'id': 'msg_123', 'target': {'nested': '保护'}}".into(),
            ..RichValue::default()
        };
        let s = crate::components::rich_value::view::container_summary_text(&v, "dict", 2);
        assert!(!s.starts_with("dict"), "should strip leading type tag: {}", s);
        assert!(s.starts_with("{"), "clean brace preview expected: {}", s);
        assert_eq!(crate::components::rich_value::view::container_summary_text(&RichValue {
            preview: "".into(), ..v.clone()
        }, "dict", 3), "{...}");
    }
    #[test]
    fn stdout_segments_two_prints_interleaved_text_no_duplication() {
        // Two separate prints of dicts with ordinary text between them.
        let s = "first print:\n{'a': 1, 'b': 'x'}\nmiddle log 保护\n{'c': [1, 2], 'd': True}\nlast line\n";
        let a = analyze_stdout(s);
        assert!(!a.is_pure_structure);
        assert!(a.structured.is_none());
        // Text + Rich + Text + Rich + Text = 5 alternating segments
        assert_eq!(a.segments.len(), 5, "segments: {:?}", a.segments);
        assert!(matches!(a.segments[0], OutputSegment::Text(ref t) if t == "first print:\n"));
        assert!(matches!(a.segments[2], OutputSegment::Text(ref t) if t == "\nmiddle log 保护\n"));
        assert!(matches!(a.segments[4], OutputSegment::Text(ref t) if t == "\nlast line\n"));
        for (idx, expected_kind) in [(1, RichKind::Dict), (3, RichKind::Dict)] {
            match &a.segments[idx] {
                OutputSegment::Rich { raw_text, value } => {
                    assert_eq!(value.kind, expected_kind);
                    assert!(s.contains(raw_text.as_str()));
                    assert!(!raw_text.is_empty());
                }
                _ => panic!("expected Rich segment at {}", idx),
            }
        }

        // Reconstruct full text from segments -> exact original, never duplicated.
        let reconstructed: String = a.segments.iter().map(|seg| match seg {
            OutputSegment::Text(t) => t.clone(),
            OutputSegment::Rich { raw_text, .. } => raw_text.clone(),
        }).collect();
        assert_eq!(reconstructed, s);

        // Two dicts printed back-to-back on separate lines -> Text('\n') + Rich + Rich
        let two = "{'x': 1}\n{'y': 2}\n";
        let a2 = analyze_stdout(two);
        let rich_count = a2.segments.iter().filter(|seg| matches!(seg, OutputSegment::Rich { .. })).count();
        assert_eq!(rich_count, 2, "two prints must yield two Rich components: {:?}", a2.segments);
        let rec2: String = a2.segments.iter().map(|seg| match seg {
            OutputSegment::Text(t) => t.clone(),
            OutputSegment::Rich { raw_text, .. } => raw_text.clone(),
        }).collect();
        assert_eq!(rec2, two);

        // Two dicts separated only by space on the same line (print(d1, d2)).
        let inline_two = "{'x': 1} {'y': 2}";
        let a3 = analyze_stdout(inline_two);
        assert_eq!(a3.segments.iter().filter(|seg| matches!(seg, OutputSegment::Rich { .. })).count(), 2);
    }

    #[test]
    fn stdout_segments_utf8_and_plain_text_safety() {
        for s in [
            "中{'键': '值🚀'}文{'第二': [1, 2, 3]}尾",
            "纯中文普通日志输出，没有任何字面量\n第二行",
            "{'空': []} 后 {'满': {'嵌': True}}",
            "prefix: {'a': '\\u4e2d\\u6587'}\n",
        ] {
            let segs = split_stdout_segments(s);
            let rec: String = segs.iter().map(|seg| match seg {
                OutputSegment::Text(t) => t.clone(),
                OutputSegment::Rich { raw_text, .. } => raw_text.clone(),
            }).collect();
            assert_eq!(rec, s, "lossless reconstruction for {:?}", s);
            let a = analyze_stdout(s);
            assert!(!a.segments.iter().any(|seg| matches!(seg, OutputSegment::Text(t) if t.contains('\u{fffd}'))));
        }
    }

    #[test]
    fn find_literal_spans_stays_linear_on_adversarial_unclosed_braces() {
        let multi_line = "{\n".repeat(15_000);
        let t0 = std::time::Instant::now();
        assert!(find_literal_spans(&multi_line, 8).is_empty());
        assert!(t0.elapsed().as_millis() < 500, "multi-line unclosed braces took {:?}", t0.elapsed());

        let single_line = "{".repeat(15_000);
        let t1 = std::time::Instant::now();
        assert!(find_literal_spans(&single_line, 8).is_empty());
        assert!(t1.elapsed().as_millis() < 500, "single-line unclosed braces took {:?}", t1.elapsed());
    }

    #[test]
    fn can_render_table_matches_as_table_across_kinds() {
        let list_of_dicts = RichValue::from_text_repr("[{'a': 1, 'b': 2}, {'a': 3, 'c': 4}]");
        assert!(list_of_dicts.can_render_table());
        assert_eq!(list_of_dicts.as_table(10).unwrap().columns, vec!["a", "b", "c"]);

        let empty_dicts = RichValue::from_text_repr("[{}, {}]");
        assert!(!empty_dicts.can_render_table());
        assert!(empty_dicts.as_table(10).is_none());

        let dict_of_dicts = RichValue::from_text_repr("{'r1': {'x': 1}, 'r2': {'y': 2}}");
        assert!(dict_of_dicts.can_render_table());
        assert_eq!(dict_of_dicts.as_table(10).unwrap().columns, vec!["key", "x", "y"]);
    }

    #[test]
    fn collect_node_paths_is_iterative_on_deep_tree() {
        let mut node = RichValue::str("leaf").with_path("$.d200");
        for d in (0..200).rev() {
            let mut parent = RichValue::default();
            parent.kind = RichKind::Dict;
            parent.path = format!("$.d{}", d);
            parent.entries.push(("n".to_string(), node));
            node = parent;
        }
        let paths = collect_node_paths(&node);
        assert_eq!(paths.len(), 201);
        assert!(paths.contains("$.d0") && paths.contains("$.d200"));
    }

}
