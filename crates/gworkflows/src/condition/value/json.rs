use gobby_core::json::Json;
use num_traits::ToPrimitive;
use serde_json::{Value as JsonValue, json};

use super::{Dict, OpaqueKind, Result, Value, ValueErrorKind, error, int, string};

fn object(entries: impl IntoIterator<Item = (Value, Value)>) -> Value {
    let mut dict = Dict::new();
    for (key, value) in entries {
        dict.insert(key, value)
            .expect("JSON object keys are strings");
    }
    Value::Dict(dict)
}

/// Deepest container nesting a JSON import admits, so values reaching `clone`, `to_json` and
/// drop stay shallow. `Json::parse` recurses once per level and enforces no limit of its own.
pub const MAX_JSON_DEPTH: usize = 128;

/// Whether raw JSON text opens more than [`MAX_JSON_DEPTH`] containers at once. Brackets inside
/// strings do not count; malformed text is left for the parser to refuse.
fn text_depth_exceeds(text: &str) -> bool {
    let (mut depth, mut in_string, mut escaped) = (0_usize, false, false);
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > MAX_JSON_DEPTH {
                    return true;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// Container nesting of a DOM, measured without recursion so a hostile DOM cannot overflow it.
fn json_depth(value: &JsonValue) -> usize {
    let mut deepest = 0;
    let mut pending = vec![(value, 0_usize)];
    while let Some((value, depth)) = pending.pop() {
        let children: Box<dyn Iterator<Item = &JsonValue>> = match value {
            JsonValue::Array(values) => Box::new(values.iter()),
            JsonValue::Object(entries) => Box::new(entries.values()),
            _ => continue,
        };
        let depth = depth + 1;
        if depth > MAX_JSON_DEPTH {
            return depth;
        }
        deepest = deepest.max(depth);
        pending.extend(children.map(|child| (child, depth)));
    }
    deepest
}

fn from_core_json(value: Json) -> Value {
    match value {
        Json::Null => Value::None,
        Json::Bool(value) => Value::Bool(value),
        Json::Int(digits) => Value::Int(digits.parse().expect("validated JSON integer")),
        Json::Float(value) => Value::Float(value),
        Json::Str(value) => string(value),
        Json::Array(values) => Value::List(values.into_iter().map(from_core_json).collect()),
        Json::Object(entries) => object(
            entries
                .into_iter()
                .map(|(key, value)| (string(key), from_core_json(value))),
        ),
    }
}

impl Value {
    /// Import raw JSON before a DOM can round large integers or reorder object keys.
    /// Refuses more than [`MAX_JSON_DEPTH`] nested containers before parsing.
    pub fn from_raw_json(text: &str) -> Result<Self> {
        if text_depth_exceeds(text) {
            return Err(error(
                ValueErrorKind::ValueError,
                "JSON value nests too deeply",
            ));
        }
        Json::parse(text)
            .map(from_core_json)
            .map_err(|_| error(ValueErrorKind::ValueError, "invalid JSON value"))
    }

    /// Import an existing DOM. Numeric tokens and object order lost upstream cannot be recovered.
    /// Refuses more than [`MAX_JSON_DEPTH`] nested containers, as `from_raw_json` does.
    pub fn from_json(value: &JsonValue) -> Result<Self> {
        if json_depth(value) > MAX_JSON_DEPTH {
            return Err(error(
                ValueErrorKind::ValueError,
                "JSON value nests too deeply",
            ));
        }
        Ok(Self::from_bounded_json(value))
    }

    fn from_bounded_json(value: &JsonValue) -> Self {
        match value {
            JsonValue::Null => Self::None,
            JsonValue::Bool(value) => Self::Bool(*value),
            JsonValue::Number(value) => {
                if let Some(value) = value.as_i64() {
                    int(value)
                } else if let Some(value) = value.as_u64() {
                    int(value)
                } else {
                    Self::Float(value.as_f64().expect("serde_json number is a finite float"))
                }
            }
            JsonValue::String(value) => string(value.as_str()),
            JsonValue::Array(values) => {
                Self::List(values.iter().map(Self::from_bounded_json).collect())
            }
            JsonValue::Object(entries) => object(
                entries
                    .iter()
                    .map(|(key, value)| (string(key.as_str()), Self::from_bounded_json(value))),
            ),
        }
    }

    /// Project values outside the JSON DOM's domain into explicit tagged objects.
    pub fn to_json(&self) -> JsonValue {
        // Each level's frame is large (the json! temporaries), so grow the stack between levels.
        stacker::maybe_grow(128 * 1024, 1024 * 1024, || self.to_json_node())
    }

    fn to_json_node(&self) -> JsonValue {
        match self {
            Self::None => JsonValue::Null,
            Self::Bool(value) => json!(value),
            Self::Int(value) => {
                if let Some(value) = value.to_i64() {
                    json!(value)
                } else if let Some(value) = value.to_u64() {
                    json!(value)
                } else {
                    json!({"$python": "int", "value": value.to_string()})
                }
            }
            Self::Float(value) => float(*value),
            Self::Complex { re, im } => {
                json!({"$python": "complex", "real": float(*re), "imag": float(*im)})
            }
            Self::Str(value) => json!(value.as_ref()),
            Self::Bytes(value) => json!({"$python": "bytes", "value": value.as_ref()}),
            Self::List(values) => JsonValue::Array(values.iter().map(Self::to_json).collect()),
            Self::Tuple(values) => json!({"$python": "tuple", "value": json_values(values)}),
            Self::Dict(dict) => {
                let object: Option<serde_json::Map<String, JsonValue>> = dict
                    .iter()
                    .map(|(key, value)| match key {
                        Self::Str(key) => Some((key.to_string(), value.to_json())),
                        _ => None,
                    })
                    .collect();
                match object {
                    Some(object) => JsonValue::Object(object),
                    None => {
                        json!({"$python": "dict", "entries": dict.iter().map(|(key, value)| [key.to_json(), value.to_json()]).collect::<Vec<_>>()})
                    }
                }
            }
            Self::View(view) => {
                json!({"$python": view.kind().name(), "value": view.values().map(|value| value.to_json()).collect::<Vec<_>>()})
            }
            Self::Builtin(builtin) => json!({"$python": "builtin", "name": builtin.name()}),
            Self::Helper(name) => json!({"$python": "helper", "name": name.as_ref()}),
            Self::Opaque(OpaqueKind::Generator(_)) => json!({"$python": "generator"}),
            Self::Opaque(OpaqueKind::BoundMethod(_)) => json!({"$python": "bound_method"}),
        }
    }
}

fn json_values(values: &[Value]) -> Vec<JsonValue> {
    values.iter().map(Value::to_json).collect()
}

fn float(value: f64) -> JsonValue {
    if value.is_finite() {
        json!(value)
    } else {
        json!({"$python": "float", "value": gobby_core::json::python_float_repr(value)})
    }
}
