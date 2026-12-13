//! Pydantic's lax `int`, with its error messages.

use std::borrow::Cow;

use serde_json::Value;

const NOT_INT: &str = "Input should be a valid integer";
const UNREADABLE_INT: &str =
    "Input should be a valid integer, unable to parse string as an integer";
const FRACTIONAL_INT: &str = "Input should be a valid integer, got a number with a fractional part";
const INFINITE_INT: &str = "Input should be a finite number";

/// pydantic-core removes digit separators unless one leads, trails or doubles.
pub fn strip_underscores(text: &str) -> Option<String> {
    if !text.contains('_') || text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        return None;
    }
    Some(text.replace('_', ""))
}

/// pydantic lax `int`.
pub fn lax_int(value: &Value) -> Result<i128, String> {
    match value {
        Value::Bool(flag) => Ok(i128::from(u8::from(*flag))),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                return Ok(i128::from(int));
            }
            if let Some(int) = number.as_u64() {
                return Ok(i128::from(int));
            }
            let float = number.as_f64().unwrap_or(f64::NAN);
            if !float.is_finite() {
                Err(INFINITE_INT.to_owned())
            } else if float.fract() != 0.0 {
                Err(FRACTIONAL_INT.to_owned())
            } else {
                // Checked integral and finite; the cast saturates beyond 2^127.
                Ok(float as i128)
            }
        }
        Value::String(text) => parse_int(text).ok_or_else(|| UNREADABLE_INT.to_owned()),
        _ => Err(NOT_INT.to_owned()),
    }
}

/// pydantic-core `str_as_int`: trimmed, then optional `.000` and digit separators.
fn parse_int(text: &str) -> Option<i128> {
    integer_text(text)?.parse().ok()
}

pub(crate) fn integer_text(text: &str) -> Option<Cow<'_, str>> {
    let text = text.trim();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if !digits.as_bytes().first()?.is_ascii_digit() {
        return None;
    }
    // Pydantic consumes a nonempty zero fraction before stripping integer separators.
    let whole = match text.split_once('.') {
        Some((whole, fraction))
            if !fraction.is_empty() && fraction.bytes().all(|byte| byte == b'0') =>
        {
            whole
        }
        Some(_) => return None,
        None => text,
    };
    let whole = if whole.contains('_') {
        Cow::Owned(strip_underscores(whole)?)
    } else {
        Cow::Borrowed(whole)
    };
    let digits = whole.strip_prefix(['+', '-']).unwrap_or(&whole);
    digits
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then_some(whole)
}
