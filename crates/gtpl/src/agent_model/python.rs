//! Python and pydantic scalar semantics the agent body model depends on.

pub(crate) use gobby_core::pydantic_int::lax_int;
use gobby_core::pydantic_int::strip_underscores;
use serde_json::{Number, Value};
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

const NOT_BOOL: &str = "Input should be a valid boolean";
const UNREADABLE_BOOL: &str = "Input should be a valid boolean, unable to interpret input";
const NOT_NUMBER: &str = "Input should be a valid number";
const UNREADABLE_NUMBER: &str =
    "Input should be a valid number, unable to parse string as a number";

/// Python `str.isspace` for one character.
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python `str.strip()` with no arguments.
pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// Python `repr(str)`.
pub(crate) fn repr(text: &str) -> String {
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

/// Python `str.isprintable`: the space, or a character outside the Other (Cc, Cf, Cs, Co,
/// Cn) and Separator (Zs, Zl, Zp) general categories, read from the `unicode-properties`
/// tables. A code point those tables assign and the running Python's older tables do not
/// prints raw here and escaped by Python.
fn printable(c: char) -> bool {
    c == ' '
        || !matches!(
            c.general_category_group(),
            GeneralCategoryGroup::Other | GeneralCategoryGroup::Separator
        )
}

/// Python `repr(list[str])`.
pub(super) fn repr_list(items: &[&str]) -> String {
    let parts: Vec<String> = items.iter().map(|item| repr(item)).collect();
    format!("[{}]", parts.join(", "))
}

/// pydantic lax `bool`.
pub(crate) fn lax_bool(value: &Value) -> Result<bool, String> {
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
pub(crate) fn lax_float(value: &Value) -> Result<Value, String> {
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
