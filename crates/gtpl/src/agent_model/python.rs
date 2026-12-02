//! Python and pydantic scalar semantics the agent body model depends on.

use serde_json::{Number, Value};

const NOT_BOOL: &str = "Input should be a valid boolean";
const UNREADABLE_BOOL: &str = "Input should be a valid boolean, unable to interpret input";
const NOT_NUMBER: &str = "Input should be a valid number";
const UNREADABLE_NUMBER: &str =
    "Input should be a valid number, unable to parse string as a number";
const NOT_INT: &str = "Input should be a valid integer";
const UNREADABLE_INT: &str =
    "Input should be a valid integer, unable to parse string as an integer";
const FRACTIONAL_INT: &str = "Input should be a valid integer, got a number with a fractional part";
const INFINITE_INT: &str = "Input should be a finite number";

/// Python `str.isspace` for one character.
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python `str.strip()` with no arguments.
pub(super) fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// Python `repr(str)`.
pub(super) fn repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if printable(c) => out.push(c),
            c if u32::from(c) <= 0xff => out.push_str(&format!("\\x{:02x}", u32::from(c))),
            c if u32::from(c) <= 0xffff => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push_str(&format!("\\U{:08x}", u32::from(c))),
        }
    }
    out.push(quote);
    out
}

/// Python `str.isprintable` for the characters agent definitions can carry: controls,
/// separators other than the ASCII space, and format characters are escaped.
fn printable(c: char) -> bool {
    if c == ' ' {
        return true;
    }
    if c.is_control() || c.is_whitespace() {
        return false;
    }
    !matches!(
        u32::from(c),
        0xad | 0x600..=0x605
            | 0x61c
            | 0x6dd
            | 0x70f
            | 0x180e
            | 0x200b..=0x200f
            | 0x202a..=0x202e
            | 0x2060..=0x2064
            | 0x2066..=0x206f
            | 0xd800..=0xdfff
            | 0xe000..=0xf8ff
            | 0xfeff
            | 0xfff9..=0xfffb
    )
}

/// Python `repr(list[str])`.
pub(super) fn repr_list(items: &[&str]) -> String {
    let parts: Vec<String> = items.iter().map(|item| repr(item)).collect();
    format!("[{}]", parts.join(", "))
}

/// pydantic-core removes digit separators unless one leads, trails or doubles.
fn strip_underscores(text: &str) -> Option<String> {
    if !text.contains('_') || text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        return None;
    }
    Some(text.replace('_', ""))
}

/// pydantic lax `bool`.
pub(super) fn lax_bool(value: &Value) -> Result<bool, String> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::Number(number) => number_bool(number),
        Value::String(text) => {
            const TRUE: [&str; 6] = ["1", "on", "t", "true", "y", "yes"];
            const FALSE: [&str; 6] = ["0", "off", "f", "false", "n", "no"];
            if TRUE.iter().any(|word| word.eq_ignore_ascii_case(text)) {
                Ok(true)
            } else if FALSE.iter().any(|word| word.eq_ignore_ascii_case(text)) {
                Ok(false)
            } else {
                Err(UNREADABLE_BOOL.to_owned())
            }
        }
        _ => Err(NOT_BOOL.to_owned()),
    }
}

fn number_bool(number: &Number) -> Result<bool, String> {
    if let Some(int) = number.as_i64() {
        return match int {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(UNREADABLE_BOOL.to_owned()),
        };
    }
    if number.is_u64() {
        return Err(UNREADABLE_BOOL.to_owned());
    }
    let float = number.as_f64().unwrap_or(f64::NAN);
    if !float.is_finite() || float.fract() != 0.0 {
        Err(NOT_BOOL.to_owned())
    } else if float == 0.0 {
        Ok(false)
    } else if float == 1.0 {
        Ok(true)
    } else {
        Err(UNREADABLE_BOOL.to_owned())
    }
}

/// pydantic lax `float`, dumped in JSON mode (non-finite values dump as null).
pub(super) fn lax_float(value: &Value) -> Result<Value, String> {
    let float = match value {
        Value::Bool(flag) => f64::from(u8::from(*flag)),
        Value::Number(number) => number.as_f64().ok_or_else(|| NOT_NUMBER.to_owned())?,
        Value::String(text) => parse_float(text).ok_or_else(|| UNREADABLE_NUMBER.to_owned())?,
        _ => return Err(NOT_NUMBER.to_owned()),
    };
    Ok(float_value(float))
}

pub(super) fn float_value(float: f64) -> Value {
    Number::from_f64(float).map_or(Value::Null, Value::Number)
}

fn parse_float(text: &str) -> Option<f64> {
    let text = text.trim();
    if let Ok(float) = text.parse::<f64>() {
        return Some(float);
    }
    strip_underscores(text)?.parse::<f64>().ok()
}

/// pydantic lax `int`.
pub(super) fn lax_int(value: &Value) -> Result<i128, String> {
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
    fn decimal_zeros(text: &str) -> Option<&str> {
        let (whole, fraction) = text.split_once('.')?;
        fraction.chars().all(|c| c == '0').then_some(whole)
    }
    let text = text.trim();
    let attempt = |candidate: &str| candidate.parse::<i128>().ok();
    if let Some(int) = attempt(text) {
        return Some(int);
    }
    if let Some(int) = decimal_zeros(text).and_then(attempt) {
        return Some(int);
    }
    let stripped = strip_underscores(text)?;
    attempt(&stripped).or_else(|| decimal_zeros(&stripped).and_then(attempt))
}
