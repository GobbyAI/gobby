//! The configured length cap on regexes in stored definitions.

use serde_json::Value;
use serde_json::value::RawValue;

use crate::pydantic_int::{integer_text, lax_int};

/// The cap's `config_store` key.
pub const KEY: &str = "workflow.definition_regex_max_length";
/// The cap when no row sets it.
pub const DEFAULT: usize = 2048;
// The Python config reader uses json.loads and Pydantic's integer conversion.
const PYTHON_MAX_INTEGER_DIGITS: usize = 4300;

/// Read a stored cap as Python's config reader does, or say why it is refused.
pub fn parse(raw: &RawValue) -> Result<usize, &'static str> {
    const INVALID_INTEGER: &str = "expected a positive integer";
    let text = raw.get();
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.bytes().all(|byte| byte.is_ascii_digit()) {
        if digits.len() > PYTHON_MAX_INTEGER_DIGITS {
            return Err("invalid JSON value");
        }
        return positive_decimal_cap(text).ok_or(INVALID_INTEGER);
    }

    let value = serde_json::from_str(text).map_err(|_| INVALID_INTEGER)?;
    let cap = match &value {
        Value::String(text) => integer_text(text).and_then(|text| positive_decimal_cap(&text)),
        // 2^63 is the first positive float outside Pydantic's integer range.
        Value::Number(number)
            if number
                .as_f64()
                .is_some_and(|n| n >= 9_223_372_036_854_775_808.0) =>
        {
            None
        }
        _ => lax_int(&value)
            .ok()
            .filter(|cap| *cap > 0)
            .map(|cap| usize::try_from(cap).unwrap_or(usize::MAX)),
    };
    cap.ok_or(INVALID_INTEGER)
}

fn positive_decimal_cap(text: &str) -> Option<usize> {
    let digits = text
        .strip_prefix('+')
        .unwrap_or(text)
        .trim_start_matches('0');
    if digits.is_empty() || digits.starts_with('-') || digits.len() > PYTHON_MAX_INTEGER_DIGITS {
        return None;
    }
    // Any positive cap larger than usize already exceeds every Rust string length.
    Some(digits.parse().unwrap_or(usize::MAX))
}
