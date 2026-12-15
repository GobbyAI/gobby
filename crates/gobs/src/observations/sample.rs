//! Sample projection: stored keys, structure-only hash and the redacted view.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::value::RawValue;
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
    /// Build from an already-typed value. Each number's int or float class is
    /// the one the `Value` holds. serde_json parses an integer outside the
    /// 64-bit range, and a negative zero integer, as a float where Python keeps
    /// an int, so transcript text goes through [`RedactedSample::from_json_text`].
    pub fn from_json(raw: &Map<String, Value>) -> Self {
        Self::from_map(&Node::map_from_value(raw))
    }

    /// Build from the JSON text of one object, classifying each number by its
    /// spelling as Python's `json.loads` does: with no `.`, `e` or `E` it is an
    /// int.
    pub fn from_json_text(text: &str) -> Result<Self, serde_json::Error> {
        let object: BTreeMap<String, Box<RawValue>> = serde_json::from_str(text)?;
        Ok(Self::from_map(&Node::map_from_raw(object)?))
    }

    fn from_map(map: &BTreeMap<String, Node>) -> Self {
        let mut keys: Vec<String> = map
            .keys()
            .map(|key| key.chars().take(MAX_KEY_CHARS).collect())
            .collect();
        keys.sort();
        keys.truncate(MAX_KEYS);
        Self {
            keys,
            hash: structure_hash(map),
            redacted: redact_map(map, 0),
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

/// A sample value with Python's type split. Maps sort by key in code point
/// order, which Python's `sorted` and `sort_keys` both use.
enum Node {
    Map(BTreeMap<String, Node>),
    List(Vec<Node>),
    Str(String),
    Int(Value),
    Float(Value),
    Bool(bool),
    Null,
}

impl Node {
    fn map_from_value(map: &Map<String, Value>) -> BTreeMap<String, Node> {
        map.iter()
            .map(|(key, value)| (key.clone(), Self::from_value(value)))
            .collect()
    }

    fn from_value(value: &Value) -> Self {
        match value {
            Value::Object(map) => Self::Map(Self::map_from_value(map)),
            Value::Array(items) => Self::List(items.iter().map(Self::from_value).collect()),
            Value::String(text) => Self::Str(text.clone()),
            Value::Number(number) if number.is_f64() => Self::Float(value.clone()),
            Value::Number(_) => Self::Int(value.clone()),
            Value::Bool(flag) => Self::Bool(*flag),
            Value::Null => Self::Null,
        }
    }

    /// Duplicate keys keep the last value, as `json.loads` does.
    fn map_from_raw(
        map: BTreeMap<String, Box<RawValue>>,
    ) -> Result<BTreeMap<String, Node>, serde_json::Error> {
        map.into_iter()
            .map(|(key, raw)| Ok((key, Self::from_raw(&raw)?)))
            .collect()
    }

    fn from_raw(raw: &RawValue) -> Result<Self, serde_json::Error> {
        let text = raw.get();
        Ok(match text.as_bytes().first() {
            Some(b'{') => Self::Map(Self::map_from_raw(serde_json::from_str(text)?)?),
            Some(b'[') => {
                let items: Vec<Box<RawValue>> = serde_json::from_str(text)?;
                Self::List(
                    items
                        .iter()
                        .map(|item| Self::from_raw(item))
                        .collect::<Result<_, _>>()?,
                )
            }
            Some(b'-' | b'0'..=b'9') if text.contains(['.', 'e', 'E']) => {
                Self::Float(number_value(text, "<float>"))
            }
            Some(b'-' | b'0'..=b'9') => Self::Int(number_value(text, "<int>")),
            _ => Self::from_value(&serde_json::from_str(text)?),
        })
    }
}

/// The redacted view of a number. `RawValue` has already checked the JSON
/// grammar, so a parse failure here means only that the number is outside
/// what a `Value` holds (such as 401 digits or 1e400). Its class still feeds
/// the hash, and the view shows its shape.
fn number_value(text: &str, shape: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::from(shape))
}

/// The structure fed to the hash, serialized with sorted keys.
enum Shape {
    Text(String),
    Count(usize),
    List(Vec<Shape>),
    Dict(BTreeMap<String, Shape>),
}

fn structure_hash(map: &BTreeMap<String, Node>) -> String {
    let payload = Shape::Dict(BTreeMap::from([
        ("structure".to_owned(), structure_map(map, 0)),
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

fn more_keys(map: &BTreeMap<String, Node>) -> Option<String> {
    (map.len() > MAX_DICT_ITEMS).then(|| format!("{} more keys", map.len() - MAX_DICT_ITEMS))
}

fn structure_map(map: &BTreeMap<String, Node>, depth: usize) -> Shape {
    let mut shaped: BTreeMap<String, Shape> = map
        .iter()
        .take(MAX_DICT_ITEMS)
        .map(|(key, node)| (key.clone(), structure(node, depth + 1)))
        .collect();
    if let Some(more) = more_keys(map) {
        shaped.insert("...".to_owned(), Shape::Text(more));
    }
    Shape::Dict(shaped)
}

fn structure(node: &Node, depth: usize) -> Shape {
    if depth >= MAX_DEPTH {
        return Shape::Text(shape(node));
    }
    match node {
        Node::Map(map) => structure_map(map, depth),
        Node::List(items) => Shape::Dict(BTreeMap::from([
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
        _ => Shape::Text(shape(node)),
    }
}

fn redact_map(map: &BTreeMap<String, Node>, depth: usize) -> Value {
    let mut redacted = Map::new();
    for (key, node) in map.iter().take(MAX_DICT_ITEMS) {
        let projected = if is_sensitive_key(key) {
            Value::from("[redacted]")
        } else {
            redact(node, depth + 1)
        };
        redacted.insert(key.clone(), projected);
    }
    if let Some(more) = more_keys(map) {
        redacted.insert("...".to_owned(), Value::from(more));
    }
    Value::Object(redacted)
}

fn redact(node: &Node, depth: usize) -> Value {
    if depth >= MAX_DEPTH {
        return Value::from(shape(node));
    }
    match node {
        Node::Map(map) => redact_map(map, depth),
        Node::List(items) => {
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
        Node::Str(text) => {
            let length = text.chars().count();
            if length > MAX_STRING_CHARS {
                let kept: String = text.chars().take(MAX_STRING_CHARS).collect();
                Value::from(format!("{kept}...<truncated:{length}>"))
            } else {
                Value::from(text.as_str())
            }
        }
        Node::Int(value) | Node::Float(value) => value.clone(),
        Node::Bool(flag) => Value::Bool(*flag),
        Node::Null => Value::Null,
    }
}

/// Python's `_shape`: container sizes, else the Python type name.
fn shape(node: &Node) -> String {
    match node {
        Node::Map(map) => format!("<dict:{}>", map.len()),
        Node::List(items) => format!("<list:{}>", items.len()),
        Node::Str(_) => "<str>".to_owned(),
        Node::Int(_) => "<int>".to_owned(),
        Node::Float(_) => "<float>".to_owned(),
        Node::Bool(_) => "<bool>".to_owned(),
        Node::Null => "<NoneType>".to_owned(),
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

#[cfg(test)]
#[path = "sample/tests.rs"]
mod tests;
