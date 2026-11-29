//! Python's `repr()` and `==` over the values `json.loads` builds, for the gateway's texts
//! that Python writes with them.

use gobby_core::json::python_float_repr;
use serde_json::Value;

/// Python's `repr()` of `value` as `json.loads` builds it.
pub(super) fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
            (Some(integer), _, _) => integer.to_string(),
            (None, Some(integer), _) => integer.to_string(),
            (None, None, Some(float)) => python_float_repr(float),
            (None, None, None) => number.to_string(),
        },
        Value::String(text) => str_repr(text),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let members: Vec<String> = map
                .iter()
                .map(|(key, value)| format!("{}: {}", str_repr(key), repr(value)))
                .collect();
            format!("{{{}}}", members.join(", "))
        }
    }
}

/// Python's `repr()` of a `str`: single quotes unless the text holds one and no double
/// quote, the quote and backslash escaped, `\t`, `\n` and `\r` by name, and every other
/// character Python's `str.isprintable()` refuses by its code point.
pub(super) fn str_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if printable(c) => out.push(c),
            c => {
                let code = u32::from(c);
                let escaped = match code {
                    0..=0xff => format!("\\x{code:02x}"),
                    0x100..=0xffff => format!("\\u{code:04x}"),
                    _ => format!("\\U{code:08x}"),
                };
                out.push_str(&escaped);
            }
        }
    }
    out.push(quote);
    out
}

/// Whether Python's `str.isprintable()` holds for `c`: not a control (Cc), format (Cf),
/// private-use (Co) or separator (Zs, Zl, Zp) character, the space excepted. Unassigned
/// code points (Cn) need the Unicode tables and are taken as printable, except the
/// noncharacters of the Basic Multilingual Plane's specials block.
fn printable(c: char) -> bool {
    !matches!(
        u32::from(c),
        0..=0x1f
            | 0x7f..=0xa0
            | 0xad
            | 0x600..=0x605
            | 0x61c
            | 0x6dd
            | 0x70f
            | 0x890..=0x891
            | 0x8e2
            | 0x180e
            | 0x1680
            | 0x2000..=0x200f
            | 0x2028..=0x202f
            | 0x205f..=0x2064
            | 0x2066..=0x206f
            | 0x3000
            | 0xe000..=0xf8ff
            | 0xfeff
            | 0xfff0..=0xfffb
            | 0xfffe..=0xffff
            | 0x110bd
            | 0x110cd
            | 0x13430..=0x1343f
            | 0x1bca0..=0x1bca3
            | 0x1d173..=0x1d17a
            | 0xe0001
            | 0xe0020..=0xe007f
            | 0xf0000..=0xffffd
            | 0x100000..=0x10fffd
    )
}

/// A number as Python compares it: `bool` is the integer 0 or 1.
#[derive(Clone, Copy)]
enum Number {
    Integer(i128),
    Float(f64),
}

fn number(value: &Value) -> Option<Number> {
    match value {
        Value::Bool(flag) => Some(Number::Integer(i128::from(*flag))),
        Value::Number(number) => number
            .as_i64()
            .map(|integer| Number::Integer(integer.into()))
            .or_else(|| {
                number
                    .as_u64()
                    .map(|integer| Number::Integer(integer.into()))
            })
            .or_else(|| number.as_f64().map(Number::Float)),
        _ => None,
    }
}

/// Python's `==` between two values `json.loads` builds: numbers compare by value across
/// `int`, `float` and `bool`, and lists and dicts compare member by member.
pub(super) fn equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::String(left), Value::String(right)) => left == right,
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len() && left.iter().zip(right).all(|(l, r)| equal(l, r))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .all(|(key, value)| right.get(key).is_some_and(|other| equal(value, other)))
        }
        _ => match (number(left), number(right)) {
            (Some(Number::Integer(left)), Some(Number::Integer(right))) => left == right,
            (Some(Number::Float(left)), Some(Number::Float(right))) => left == right,
            (Some(Number::Integer(integer)), Some(Number::Float(float)))
            | (Some(Number::Float(float)), Some(Number::Integer(integer))) => {
                float.is_finite() && float.fract() == 0.0 && float as i128 == integer
            }
            _ => false,
        },
    }
}
