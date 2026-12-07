//! Sample projection: stored keys, structure-only hash and the redacted view.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const HASH_VERSION: &str = "unmodeled-observation-sample-v2";
const MAX_KEYS: usize = 50;
const MAX_KEY_CHARS: usize = 120;
const MAX_DICT_ITEMS: usize = 20;
const MAX_LIST_ITEMS: usize = 8;
const MAX_STRING_CHARS: usize = 240;
const MAX_DEPTH: usize = 3;
const SENSITIVE_KEY_PARTS: [&str; 6] = [
    "api_key",
    "authorization",
    "cookie",
    "password",
    "secret",
    "token",
];

/// A sample reduced to what may leave the parser: its keys, a hash of its
/// structure, and a redacted view. The raw values are never retained.
pub struct RedactedSample {
    keys: Vec<String>,
    hash: String,
    redacted: Value,
}

impl RedactedSample {
    pub fn from_json(raw: &Map<String, Value>) -> Self {
        let mut keys: Vec<String> = raw
            .keys()
            .map(|key| key.chars().take(MAX_KEY_CHARS).collect())
            .collect();
        keys.sort();
        keys.truncate(MAX_KEYS);
        Self {
            keys,
            hash: structure_hash(raw),
            redacted: redact_map(raw, 0),
        }
    }

    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    pub fn hash(&self) -> &str {
        &self.hash
    }

    pub fn redacted(&self) -> &Value {
        &self.redacted
    }
}

/// The structure fed to the hash. Keys sort by code point, as Python's
/// `sort_keys` does, which is byte order for UTF-8 strings.
enum Shape {
    Text(String),
    Count(usize),
    List(Vec<Shape>),
    Dict(BTreeMap<String, Shape>),
}

fn structure_hash(raw: &Map<String, Value>) -> String {
    let payload = Shape::Dict(BTreeMap::from([
        ("structure".to_owned(), structure_map(raw, 0)),
        ("version".to_owned(), Shape::Text(HASH_VERSION.to_owned())),
    ]));
    let mut encoded = String::new();
    write_shape(&payload, &mut encoded);
    let digest = Sha256::digest(encoded.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest.iter() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn sorted_items(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut items: Vec<(&String, &Value)> = map.iter().collect();
    items.sort_by(|left, right| left.0.cmp(right.0));
    items.truncate(MAX_DICT_ITEMS);
    items
}

fn more_keys(map: &Map<String, Value>) -> Option<String> {
    (map.len() > MAX_DICT_ITEMS).then(|| format!("{} more keys", map.len() - MAX_DICT_ITEMS))
}

fn structure_map(map: &Map<String, Value>, depth: usize) -> Shape {
    let mut shaped = BTreeMap::new();
    for (key, value) in sorted_items(map) {
        shaped.insert(key.clone(), structure(value, depth + 1));
    }
    if let Some(more) = more_keys(map) {
        shaped.insert("...".to_owned(), Shape::Text(more));
    }
    Shape::Dict(shaped)
}

fn structure(value: &Value, depth: usize) -> Shape {
    if depth >= MAX_DEPTH {
        return Shape::Text(shape(value));
    }
    match value {
        Value::Object(map) => structure_map(map, depth),
        Value::Array(items) => Shape::Dict(BTreeMap::from([
            ("type".to_owned(), Shape::Text("list".to_owned())),
            ("length".to_owned(), Shape::Count(items.len())),
            (
                "items".to_owned(),
                Shape::List(
                    items
                        .iter()
                        .take(MAX_LIST_ITEMS)
                        .map(|item| structure(item, depth + 1))
                        .collect(),
                ),
            ),
        ])),
        _ => Shape::Text(shape(value)),
    }
}

fn redact_map(map: &Map<String, Value>, depth: usize) -> Value {
    let mut redacted = Map::new();
    for (key, value) in sorted_items(map) {
        let projected = if is_sensitive_key(key) {
            Value::from("[redacted]")
        } else {
            redact(value, depth + 1)
        };
        redacted.insert(key.clone(), projected);
    }
    if let Some(more) = more_keys(map) {
        redacted.insert("...".to_owned(), Value::from(more));
    }
    Value::Object(redacted)
}

fn redact(value: &Value, depth: usize) -> Value {
    if depth >= MAX_DEPTH {
        return Value::from(shape(value));
    }
    match value {
        Value::Object(map) => redact_map(map, depth),
        Value::Array(items) => {
            let mut redacted: Vec<Value> = items
                .iter()
                .take(MAX_LIST_ITEMS)
                .map(|item| redact(item, depth + 1))
                .collect();
            if items.len() > MAX_LIST_ITEMS {
                redacted.push(Value::from(format!(
                    "... {} more items",
                    items.len() - MAX_LIST_ITEMS
                )));
            }
            Value::Array(redacted)
        }
        Value::String(text) => {
            let length = text.chars().count();
            if length > MAX_STRING_CHARS {
                let kept: String = text.chars().take(MAX_STRING_CHARS).collect();
                Value::from(format!("{kept}...<truncated:{length}>"))
            } else {
                value.clone()
            }
        }
        Value::Number(_) | Value::Bool(_) | Value::Null => value.clone(),
    }
}

/// Python's `_shape`: container sizes, else the Python type name of the
/// value `json.loads` would produce.
fn shape(value: &Value) -> String {
    match value {
        Value::Object(map) => format!("<dict:{}>", map.len()),
        Value::Array(items) => format!("<list:{}>", items.len()),
        Value::String(_) => "<str>".to_owned(),
        Value::Bool(_) => "<bool>".to_owned(),
        Value::Null => "<NoneType>".to_owned(),
        Value::Number(number) if number.is_f64() => "<float>".to_owned(),
        Value::Number(_) => "<int>".to_owned(),
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let lowered = key.to_lowercase();
    SENSITIVE_KEY_PARTS
        .iter()
        .any(|part| lowered.contains(part))
}

/// `json.dumps(..., sort_keys=True, separators=(",", ":"))` with Python's
/// default `ensure_ascii`: only printable ASCII passes through unescaped.
fn write_shape(shape: &Shape, out: &mut String) {
    match shape {
        Shape::Text(text) => write_string(text, out),
        Shape::Count(count) => {
            let _ = write!(out, "{count}");
        }
        Shape::List(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_shape(item, out);
            }
            out.push(']');
        }
        Shape::Dict(entries) => {
            out.push('{');
            for (index, (key, value)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_shape(value, out);
            }
            out.push('}');
        }
    }
}

fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(character),
            _ => {
                let mut units = [0u16; 2];
                for unit in character.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}
