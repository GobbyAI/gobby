//! The write-set an observer builds and the Python value semantics the observers read with.

use serde_json::{Map, Value};

use super::ObserverResult;
use crate::normalize::pyre::py_isspace;
use crate::normalize::segments::truthy;

/// An observer's view of the variables: the snapshot it was given, overlaid with every key it
/// has assigned. `finish` returns the assignments, so `Changed` is the set of keys Python
/// assigns, including an assignment of the value already held.
pub(super) struct Scratch<'v> {
    base: &'v Map<String, Value>,
    written: Map<String, Value>,
}

impl<'v> Scratch<'v> {
    pub(super) fn new(base: &'v Map<String, Value>) -> Self {
        Self {
            base,
            written: Map::new(),
        }
    }

    pub(super) fn get(&self, key: &str) -> Option<&Value> {
        self.written.get(key).or_else(|| self.base.get(key))
    }

    pub(super) fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.written.insert(key.to_owned(), value.into());
    }

    /// `bool(variables.get(key))`.
    pub(super) fn truthy(&self, key: &str) -> bool {
        self.get(key).is_some_and(truthy)
    }

    /// `variables.get(key) is True`.
    pub(super) fn is_true(&self, key: &str) -> bool {
        matches!(self.get(key), Some(Value::Bool(true)))
    }

    /// `variables.get(key) is False`.
    pub(super) fn is_false(&self, key: &str) -> bool {
        matches!(self.get(key), Some(Value::Bool(false)))
    }

    pub(super) fn finish(self) -> ObserverResult {
        if self.written.is_empty() {
            ObserverResult::Unchanged
        } else {
            ObserverResult::Changed(self.written)
        }
    }
}

/// Python `value == number` for a stored JSON value: `False == 0`, `True == 1` and
/// `0.0 == 0` all hold.
pub(super) fn py_eq_int(value: Option<&Value>, number: i64) -> bool {
    match value {
        Some(Value::Bool(flag)) => i64::from(*flag) == number,
        Some(Value::Number(stored)) => match stored.as_i64() {
            Some(int) => int == number,
            None => stored.as_u64().is_none() && stored.as_f64() == Some(number as f64),
        },
        _ => false,
    }
}

/// `_int_or_none` (observer_context_usage.py:524-530): `None` and bools take the default, and
/// `int(value)` truncates a float and parses a numeric string. An integer beyond `i64` takes
/// the default.
pub(super) fn int_or_none(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64().or_else(|| {
            let float = number.as_f64()?;
            if number.as_u64().is_some() || !float.is_finite() {
                return None;
            }
            let truncated = float.trunc();
            (i64::MIN as f64..i64::MAX as f64)
                .contains(&truncated)
                .then_some(truncated as i64)
        }),
        Value::String(text) => py_int_text(text),
        _ => None,
    }
}

/// Python `int(text)` for base-10 ASCII digits: surrounding whitespace, one sign, and single
/// underscores between digits.
fn py_int_text(text: &str) -> Option<i64> {
    let trimmed = text.trim_matches(py_isspace);
    let (negative, digits) = match trimmed.as_bytes().first()? {
        b'-' => (true, &trimmed[1..]),
        b'+' => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.chars().all(|ch| ch.is_ascii_digit() || ch == '_')
    {
        return None;
    }
    let plain: String = digits.chars().filter(|ch| *ch != '_').collect();
    let magnitude: i64 = plain.parse().ok()?;
    Some(if negative { -magnitude } else { magnitude })
}

/// Python's `bytes.splitlines()`: `\r\n`, `\r` and `\n` end a line; a final empty piece is
/// dropped.
pub(super) fn byte_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\n' => {
                lines.push(&text[start..index]);
                start = index + 1;
            }
            b'\r' => {
                lines.push(&text[start..index]);
                if bytes.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// `json.loads(line)` kept only when it is an object.
pub(super) fn json_object(line: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(line) {
        Ok(Value::Object(record)) => Some(record),
        _ => None,
    }
}
