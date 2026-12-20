//! Python's query validation on the record reads. FastAPI reads Starlette's `QueryParams`
//! (the last value of a repeated key wins) and answers a query it cannot validate with 422
//! and one item per failing field, in the handler's signature order. Fields a handler never
//! reads are ignored. No value read here is logged.

use axum::{
    Json,
    http::{StatusCode, Uri},
};
use gobby_core::admission::query_pairs;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::internal_error;
use crate::store::{MemoryType, Visibility};

const INT_MESSAGE: &str = "Input should be a valid integer, unable to parse string as an integer";
const TYPES: &str = "'fact', 'preference', 'pattern' or 'context'";
const VISIBILITIES: &str = "'active', 'hidden' or 'all'";

/// One record read's query, read field by field in Python's signature order.
pub(super) struct Fields {
    pairs: Vec<(String, String)>,
    errors: Vec<Value>,
    /// An integer Python validates but Postgres cannot bind as a bigint.
    overflow: bool,
}

impl Fields {
    pub(super) fn of(uri: &Uri) -> Self {
        Self {
            pairs: query_pairs(uri.query().unwrap_or_default()),
            errors: Vec::new(),
            overflow: false,
        }
    }

    fn last(&self, name: &str) -> Option<&str> {
        self.pairs
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub(super) fn string(&self, name: &str) -> Option<String> {
        self.last(name).map(str::to_owned)
    }

    /// A required string; a missing one is Python's `missing` item.
    pub(super) fn required(&mut self, name: &str) -> String {
        match self.string(name) {
            Some(value) => value,
            None => {
                self.errors.push(json!({
                    "type": "missing", "loc": ["query", name], "msg": "Field required",
                    "input": null
                }));
                String::new()
            }
        }
    }

    pub(super) fn int(&mut self, name: &str) -> Option<i64> {
        let raw = self.last(name)?;
        match lax_int(raw) {
            Int::Valid(value) => Some(value),
            Int::Overflow => {
                self.overflow = true;
                None
            }
            Int::Invalid => {
                let item = json!({
                    "type": "int_parsing", "loc": ["query", name], "msg": INT_MESSAGE,
                    "input": raw
                });
                self.errors.push(item);
                None
            }
        }
    }

    pub(super) fn memory_type(&mut self) -> Option<MemoryType> {
        self.choice("memory_type", "enum", TYPES)
    }

    pub(super) fn visibility(&mut self) -> Visibility {
        self.choice("visibility", "literal_error", VISIBILITIES)
            .unwrap_or_default()
    }

    /// A lowercase enum Python matches exactly, with its `ctx.expected` on a miss.
    fn choice<T: DeserializeOwned>(&mut self, name: &str, kind: &str, expected: &str) -> Option<T> {
        let raw = self.last(name)?;
        if let Ok(value) = serde_json::from_value(Value::String(raw.to_owned())) {
            return Some(value);
        }
        let item = json!({
            "type": kind, "loc": ["query", name], "msg": format!("Input should be {expected}"),
            "input": raw, "ctx": {"expected": expected}
        });
        self.errors.push(item);
        None
    }

    /// Python's 422 when any field failed; otherwise its 500 when an integer cannot be
    /// bound, answered before any store call.
    pub(super) fn finish(self) -> Result<(), (StatusCode, Json<Value>)> {
        if !self.errors.is_empty() {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": self.errors})),
            ));
        }
        if self.overflow {
            return Err(internal_error());
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
enum Int {
    Valid(i64),
    Overflow,
    Invalid,
}

/// pydantic's lax string-to-int: surrounding whitespace trimmed, one optional sign, ASCII
/// digits with single underscores only between digits, and an optional fraction of zeros.
fn lax_int(raw: &str) -> Int {
    let trimmed = raw.trim();
    let (negative, body) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let (whole, fraction) = match body.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (body, None),
    };
    if fraction.is_some_and(|zeros| zeros.is_empty() || zeros.bytes().any(|byte| byte != b'0')) {
        return Int::Invalid;
    }
    let bytes = whole.as_bytes();
    let digits_only = bytes
        .iter()
        .all(|byte| byte.is_ascii_digit() || *byte == b'_');
    let edges = bytes.first().is_some_and(u8::is_ascii_digit)
        && bytes.last().is_some_and(u8::is_ascii_digit);
    if !digits_only || !edges || whole.contains("__") {
        return Int::Invalid;
    }
    let digits: String = whole.chars().filter(|char| *char != '_').collect();
    let signed = if negative {
        format!("-{digits}")
    } else {
        digits
    };
    signed.parse().map_or(Int::Overflow, Int::Valid)
}

#[cfg(test)]
#[path = "query/tests.rs"]
mod tests;
