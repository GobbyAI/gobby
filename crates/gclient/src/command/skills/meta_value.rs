//! `skills meta set`'s VALUE: Python's `json.loads`, falling back to the text itself.
//!
//! Python's `json.loads` takes more than strict JSON: `NaN`, `Infinity` and `-Infinity`,
//! unpaired surrogate escapes, integers of any size and nesting to its recursion limit.
//! Postgres `jsonb` refuses the first two, so Python's write fails with the row unchanged;
//! those are refused here before any request. Integers outside `i64..=u64` and nesting
//! deeper than [`gobby_core::json::MAX_DEPTH`] are refused too (named differences: Python
//! stores them). Text Python cannot parse at all stays a string, as in Python.

use gobby_core::json::Json;
use serde_json::value::RawValue;
use serde_json::{Map, Number, Value};

const NOT_FINITE: &str = "value is not finite JSON";
const SURROGATE: &str = "value has an unpaired surrogate";
const OUT_OF_RANGE: &str = "integer is out of range";
pub(super) const TOO_DEEP: &str = "value nests too deeply";

/// The value Python's `set_metadata` stores for `text`, or why it is refused.
pub(super) fn parse_value(text: &str) -> Result<Value, &'static str> {
    if let Ok(json) = Json::parse(text) {
        return to_value(json);
    }
    let strict = strictly(text);
    // Only text Python's parser takes reaches a refusal; anything else is plain text.
    if serde_json::from_str::<&RawValue>(&strict.text).is_err() {
        return Ok(Value::String(text.to_owned()));
    }
    Err(if strict.non_finite {
        NOT_FINITE
    } else if strict.surrogate {
        SURROGATE
    } else {
        // Valid JSON that `Json::parse` refused: it nests past `MAX_DEPTH`.
        TOO_DEEP
    })
}

/// A parsed value as this client sends it: integers within `i64..=u64` and finite floats.
fn to_value(json: Json) -> Result<Value, &'static str> {
    Ok(match json {
        Json::Null => Value::Null,
        Json::Bool(flag) => Value::Bool(flag),
        Json::Int(digits) => match digits.parse::<i64>() {
            Ok(number) => Value::from(number),
            Err(_) => Value::from(digits.parse::<u64>().map_err(|_| OUT_OF_RANGE)?),
        },
        Json::Float(number) => Value::Number(Number::from_f64(number).ok_or(NOT_FINITE)?),
        Json::Str(text) => Value::String(text),
        Json::Array(items) => {
            Value::Array(items.into_iter().map(to_value).collect::<Result<_, _>>()?)
        }
        Json::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(key, item)| Ok((key, to_value(item)?)))
                .collect::<Result<Map<_, _>, &'static str>>()?,
        ),
    })
}

/// Text with Python's two extensions made strict, and which of them it held.
struct Strict {
    text: String,
    non_finite: bool,
    surrogate: bool,
}

/// Replace each `NaN`, `Infinity` or `-Infinity` outside a string with `null`, and each
/// unpaired surrogate escape inside one with `\u0041`. `null` cannot join a neighbouring
/// token into valid JSON, so the result parses exactly when Python's parser would.
fn strictly(text: &str) -> Strict {
    let mut strict = Strict {
        text: String::with_capacity(text.len()),
        non_finite: false,
        surrogate: false,
    };
    let mut rest = text;
    let mut in_string = false;
    while let Some(character) = rest.chars().next() {
        // How many bytes of `rest` this step consumes, and what replaces them if not copied.
        let (length, replacement) = if in_string {
            match character {
                '"' => {
                    in_string = false;
                    (1, None)
                }
                '\\' => escape(rest, &mut strict.surrogate),
                other => (other.len_utf8(), None),
            }
        } else if character == '"' {
            in_string = true;
            (1, None)
        } else if let Some(token) = ["-Infinity", "Infinity", "NaN"]
            .into_iter()
            .find(|token| rest.starts_with(token))
        {
            strict.non_finite = true;
            (token.len(), Some("null"))
        } else {
            (character.len_utf8(), None)
        };
        strict.text.push_str(replacement.unwrap_or(&rest[..length]));
        rest = &rest[length..];
    }
    strict
}

/// The escape `rest` starts with: its length, and `\u0041` in place of an unpaired surrogate.
fn escape(rest: &str, surrogate: &mut bool) -> (usize, Option<&'static str>) {
    match unicode_escape(rest) {
        // A `\uXXXX` escape is six ASCII bytes, so `rest[6..]` is on a boundary.
        Some(0xD800..=0xDBFF)
            if unicode_escape(&rest[6..]).is_some_and(|low| (0xDC00..=0xDFFF).contains(&low)) =>
        {
            (12, None)
        }
        Some(0xD800..=0xDFFF) => {
            *surrogate = true;
            (6, Some("\\u0041"))
        }
        Some(_) => (6, None),
        // Any other escape is the backslash and the one character after it, if any.
        None => (1 + rest[1..].chars().next().map_or(0, char::len_utf8), None),
    }
}

/// The code unit of a `\uXXXX` escape at the start of `text`.
fn unicode_escape(text: &str) -> Option<u32> {
    let digits = text.strip_prefix("\\u")?.get(..4)?;
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}
