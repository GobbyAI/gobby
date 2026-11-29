//! Python's `repr()` and `==` over the values `json.loads` builds, for the gateway's texts
//! that Python writes with them, and the integer literals those values cannot carry.

use gobby_core::json::python_float_repr;
use serde_json::Value;
use std::sync::OnceLock;
use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};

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

/// Whether Python's `str.isprintable()` holds for `c`: the space, or a character outside
/// the Other (Cc, Cf, Cs, Co, Cn) and Separator (Zs, Zl, Zp) general categories, read from
/// the `unicode-properties` crate's Unicode tables. A code point those tables assign and
/// the running Python's older tables do not prints raw here and escaped by Python.
fn printable(c: char) -> bool {
    c == ' '
        || !matches!(
            c.general_category_group(),
            GeneralCategoryGroup::Other | GeneralCategoryGroup::Separator
        )
}

/// The ASCII digit Python's `float()` reads for `c`: `c` itself when it is an ASCII digit,
/// and for any other Unicode decimal digit (general category Nd) the ASCII digit of its
/// value. Unicode assigns decimal digits only in runs of ten ascending from zero, so a
/// digit's value is its distance from the start of its run of digits, modulo ten. The
/// tables are the `unicode-properties` crate's, as `printable` reads them: a digit those
/// tables assign and the running Python's older tables do not reads as a digit here and
/// is refused by Python's `float()`.
pub(super) fn decimal_digit(c: char) -> Option<char> {
    if c.is_ascii_digit() {
        return Some(c);
    }
    if !decimal(c) {
        return None;
    }
    let code = u32::from(c);
    let starts = decimal_run_starts();
    let start = starts[starts.partition_point(|start| *start <= code) - 1];
    char::from_digit((code - start) % 10, 10)
}

fn decimal(c: char) -> bool {
    c.general_category() == GeneralCategory::DecimalNumber
}

/// The first code point of every contiguous run of decimal digits, ascending, read once
/// from the tables so each digit's lookup is one binary search.
fn decimal_run_starts() -> &'static [u32] {
    static STARTS: OnceLock<Vec<u32>> = OnceLock::new();
    STARTS.get_or_init(|| {
        let mut starts = Vec::new();
        let mut previous_decimal = false;
        for c in '\0'..=char::MAX {
            let current = decimal(c);
            if current && !previous_decimal {
                starts.push(u32::from(c));
            }
            previous_decimal = current;
        }
        starts
    })
}

/// Whether the JSON `text` writes, outside its string literals, an integer literal Python's
/// `json.loads` builds as an exact `int` but serde_json holds as a float: `-0`, or an
/// integer beyond both 64-bit ranges. A literal with a fraction or an exponent is a float
/// in both.
pub(super) fn writes_an_integer_held_as_float(text: &[u8]) -> bool {
    let mut at = 0;
    while let Some(&byte) = text.get(at) {
        match byte {
            b'"' => {
                at += 1;
                while let Some(&byte) = text.get(at) {
                    at += if byte == b'\\' { 2 } else { 1 };
                    if byte == b'"' {
                        break;
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let start = at;
                while text.get(at).is_some_and(|byte| {
                    matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                }) {
                    at += 1;
                }
                let literal = std::str::from_utf8(&text[start..at]).unwrap_or_default();
                let integer = !literal.contains(['.', 'e', 'E']);
                if integer
                    && (literal == "-0"
                        || (literal.parse::<i64>().is_err() && literal.parse::<u64>().is_err()))
                {
                    return true;
                }
            }
            _ => at += 1,
        }
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_follows_pythons_other_and_separator_categories() {
        let chars = [
            ' ',
            'a',
            '\u{377}',
            '\u{1f600}',
            '\u{0}',
            '\u{7f}',
            '\u{a0}',
            '\u{ad}',
            '\u{378}',
            '\u{2028}',
            '\u{2029}',
            '\u{3000}',
            '\u{e000}',
            '\u{fffe}',
            '\u{1ffff}',
            '\u{e0080}',
        ];
        let observed: Vec<(char, bool)> = chars.iter().map(|c| (*c, printable(*c))).collect();
        let wanted: Vec<(char, bool)> = chars
            .iter()
            .enumerate()
            .map(|(at, c)| (*c, at < 4))
            .collect();
        assert_eq!(observed, wanted);
    }

    #[test]
    fn decimal_digits_read_as_their_ascii_digit_and_other_numerals_do_not() {
        let rows = [
            ('7', Some('7')),
            ('\u{660}', Some('0')),
            ('\u{669}', Some('9')),
            ('\u{966}', Some('0')),
            ('\u{ff15}', Some('5')),
            ('\u{1d7ce}', Some('0')),
            ('\u{1d7d8}', Some('0')),
            ('\u{1d7ff}', Some('9')),
            ('\u{1e950}', Some('0')),
            ('\u{1fbf0}', Some('0')),
            ('\u{1fbf9}', Some('9')),
            ('a', None),
            ('\u{b2}', None),
            ('\u{bd}', None),
            ('\u{216b}', None),
            ('\u{3000}', None),
        ];
        let observed: Vec<(char, Option<char>)> =
            rows.iter().map(|(c, _)| (*c, decimal_digit(*c))).collect();
        assert_eq!(observed, rows);
    }

    #[test]
    fn every_run_of_decimal_digits_is_whole_tens_counting_up_from_zero() {
        let starts = decimal_run_starts();
        let mut odd_runs = Vec::new();
        for start in starts {
            let length = (*start..)
                .take_while(|code| char::from_u32(*code).is_some_and(decimal))
                .count();
            let digits: String = (*start..)
                .take(length)
                .filter_map(char::from_u32)
                .filter_map(decimal_digit)
                .collect();
            let wanted: String = "0123456789".chars().cycle().take(length).collect();
            if length % 10 != 0 || digits != wanted {
                odd_runs.push((*start, length, digits));
            }
        }
        assert!(starts.len() > 60, "{} runs", starts.len());
        assert_eq!(odd_runs, Vec::new());
    }

    #[test]
    fn an_integer_serde_json_holds_as_a_float_is_found_outside_strings_only() {
        let rows = [
            (r#"{"n": -0}"#, true),
            (r#"[1, -0]"#, true),
            (r#"{"n": 123456789012345678901234567890}"#, true),
            (r#"{"n": -9223372036854775809}"#, true),
            (r#"{"n": 18446744073709551616}"#, true),
            (r#"{"n": 18446744073709551615}"#, false),
            (r#"{"n": -9223372036854775808}"#, false),
            (r#"{"n": 0, "m": -1}"#, false),
            (r#"{"n": -0.0, "m": 1e30, "k": 1e-0, "j": 1.5E-0}"#, false),
            (
                r#"{"n": "-0", "m": "123456789012345678901234567890"}"#,
                false,
            ),
            (r#"{"n\" -0": "\\", "m": -0}"#, true),
            (r#"{"n\" -0": "\\"}"#, false),
        ];
        let observed: Vec<(&str, bool)> = rows
            .iter()
            .map(|(text, _)| (*text, writes_an_integer_held_as_float(text.as_bytes())))
            .collect();
        assert_eq!(observed, rows);
    }
}
