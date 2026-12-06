//! Pydantic's lax Python-mode coercion of one decoded `config_store` value.
//!
//! Python reads a stored row with `json.loads` and validates the decoded value with
//! `DaemonConfig.model_validate`, which is not strict, so a string, a float or a boolean may
//! stand in for an integer or a boolean. `tests/contracts/gw2/test_gw2_vectors.py` records
//! pydantic's answers in `config_coercion.json`, and these functions accept exactly those.

use serde_json::Value;

/// Strings pydantic reads as `False` and `True`, compared ignoring ASCII case.
const FALSE_WORDS: [&str; 6] = ["0", "off", "f", "false", "n", "no"];
const TRUE_WORDS: [&str; 6] = ["1", "on", "t", "true", "y", "yes"];

/// An `int` field's value: a JSON integer, a boolean as 1 or 0, a finite float with no
/// fractional part, or a string in pydantic's integer grammar. `None` refuses the value, as
/// does an integer beyond `i64`, which every offload bound already refuses.
pub(super) fn int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().and_then(float_int)),
        Value::String(text) => str_int(text),
        _ => None,
    }
}

/// A float with no fractional part, inside `i64`.
fn float_int(number: f64) -> Option<i64> {
    // 2^63: the first float past `i64::MAX`.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    let whole = number.is_finite() && number.fract() == 0.0;
    // The range check makes the cast exact.
    (whole && (-LIMIT..LIMIT).contains(&number)).then_some(number as i64)
}

/// Pydantic's integer string: surrounding Unicode `White_Space` (Rust's `str::trim`), one
/// optional sign, ASCII digits with single underscores between them, and an optional `.`
/// followed by one or more zeros.
fn str_int(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let integral = match trimmed.split_once('.') {
        Some((integral, zeros)) if !zeros.is_empty() && zeros.bytes().all(|b| b == b'0') => {
            integral
        }
        Some(_) => return None,
        None => trimmed,
    };
    let (negative, digits) = match integral.as_bytes().first() {
        Some(b'-') => (true, &integral[1..]),
        Some(b'+') => (false, &integral[1..]),
        _ => (false, integral),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return None;
    }
    let mut magnitude: i64 = 0;
    for byte in digits.bytes() {
        match byte {
            b'_' => {}
            b'0'..=b'9' => {
                magnitude = magnitude
                    .checked_mul(10)?
                    .checked_add(i64::from(byte - b'0'))?;
            }
            _ => return None,
        }
    }
    Some(if negative { -magnitude } else { magnitude })
}

/// A `bool` field's value: a JSON boolean, the number 0 or 1 (integer or float), or one of
/// pydantic's words in any ASCII case, untrimmed. `None` refuses the value.
pub(super) fn boolean(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        // A float pattern compares with `==`, so `-0.0` reads as `0.0`, as in Python.
        Value::Number(number) => match number.as_f64() {
            Some(0.0) => Some(false),
            Some(1.0) => Some(true),
            _ => None,
        },
        Value::String(text) => {
            let word = |words: &[&str]| words.iter().any(|w| text.eq_ignore_ascii_case(w));
            if word(&FALSE_WORDS) {
                Some(false)
            } else if word(&TRUE_WORDS) {
                Some(true)
            } else {
                None
            }
        }
        _ => None,
    }
}
