//! Rendered-string coercion and Python's `int()` and `float()` string parses.

use std::sync::Arc;

use gobby_runtime::pystr;
use gobby_workflows::condition::value::{Builtin, Value as PyValue, call_builtin};
use serde_json::{Number, Value};

/// Auto-coerce a rendered argument string to a native value: `""`, `null` and `none` become
/// null, `true`/`false` (any case) become booleans, then Python `int()` and `float()` parses
/// are tried. Non-strings pass through.
///
/// Mirrors `StepRenderer._coerce_value` (`renderer.py:238-267`).
pub fn coerce_value(value: Value) -> Value {
    let Value::String(text) = &value else {
        return value;
    };
    if text.is_empty() {
        return Value::Null;
    }
    match pystr::lower(text).as_str() {
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        "null" | "none" => return Value::Null,
        _ => {}
    }
    numeric(text).unwrap_or(value)
}

/// Python `int(text)`, then `float(text)`, as a JSON number. A value JSON cannot hold (an
/// integer past 64 bits, an infinity or a NaN) is not a number here. An integer `int()`
/// accepts never falls through to `float()`, so a wide one keeps its exact text.
pub(super) fn numeric(text: &str) -> Option<Value> {
    match python_int(text) {
        Some(parsed) => json_number(&parsed),
        None => python_float(text),
    }
}

fn python_int(text: &str) -> Option<PyValue> {
    call_builtin(
        Builtin::Int,
        vec![PyValue::Str(Arc::from(text))],
        Vec::new(),
    )
    .ok()
}

fn json_number(parsed: &PyValue) -> Option<Value> {
    match parsed.to_json() {
        number @ Value::Number(_) => Some(number),
        _ => None,
    }
}

/// [`parse_float`] as a JSON number; `None` for an infinity or a NaN, which JSON cannot hold.
fn python_float(text: &str) -> Option<Value> {
    Number::from_f64(parse_float(text)?).map(Value::Number)
}

/// Python `float(text)`, or `None` where it raises `ValueError`.
///
/// `float()` strips Python whitespace, reads Unicode decimal digits as ASCII, and admits
/// underscores only between digits; the rest of its grammar (sign, exponent, `inf`, `nan`)
/// matches Rust's `f64` parse.
fn parse_float(text: &str) -> Option<f64> {
    let ascii = pystr::strip(text)
        .chars()
        .map(|character| {
            if character.is_ascii() {
                Some(character)
            } else {
                unicode_digit(character)
            }
        })
        .collect::<Option<String>>()?;
    let bytes = ascii.as_bytes();
    let mut digits = String::with_capacity(ascii.len());
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == b'_' {
            let between_digits = index > 0
                && bytes[index - 1].is_ascii_digit()
                && bytes.get(index + 1).is_some_and(u8::is_ascii_digit);
            if !between_digits {
                return None;
            }
            continue;
        }
        digits.push(char::from(byte));
    }
    // RED stub: wrongly drops infinities and NaN.
    digits
        .parse()
        .ok()
        .filter(|parsed: &f64| parsed.is_finite())
}

/// The ASCII digit of a Unicode decimal digit, read through Python's `int()`.
fn unicode_digit(character: char) -> Option<char> {
    let mut buffer = [0; 4];
    match json_number(&python_int(character.encode_utf8(&mut buffer))?)? {
        Value::Number(number) => char::from_digit(u32::try_from(number.as_u64()?).ok()?, 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{coerce_value, numeric, parse_float};

    #[test]
    fn float_underscores_sit_between_digits() {
        assert_eq!(numeric("1_0.5"), Some(json!(10.5)));
        assert_eq!(numeric("1_.5"), None);
        assert_eq!(numeric("1._5"), None);
        assert_eq!(numeric("inf"), None);
        assert_eq!(numeric(" -2.5e1 "), Some(json!(-25.0)));
    }

    #[test]
    fn float_reads_unicode_decimal_digits() {
        assert_eq!(numeric("\u{663}.5"), Some(json!(3.5)));
        assert_eq!(numeric("\u{663}_\u{665}.0"), Some(json!(35.0)));
        assert_eq!(numeric("\u{b2}.5"), None);
    }

    #[test]
    fn integers_past_json_range_keep_their_text() {
        assert_eq!(numeric("18446744073709551615"), Some(json!(u64::MAX)));
        assert_eq!(numeric("18446744073709551618"), None);
        assert_eq!(numeric("-9223372036854775809"), None);
        assert_eq!(
            coerce_value(json!("18446744073709551618")),
            json!("18446744073709551618")
        );
        assert_eq!(
            numeric("18446744073709551618.5"),
            Some(json!(18446744073709551618.5))
        );
    }

    /// pipeline_executor_steps.py:157-166: a wait timeout goes through `float()`, which keeps
    /// infinities, NaN and overflow. JSON has no such numbers, so the JSON form stays `None`.
    #[test]
    fn float_parse_keeps_infinity_nan_and_overflow() {
        let nines = "9".repeat(400);
        let wide = format!("{nines}.5");
        let infinite = ["inf", " +Infinity ", "1e999", nines.as_str(), wide.as_str()];
        assert_eq!(infinite.map(parse_float), [Some(f64::INFINITY); 5]);
        assert_eq!(
            ["-inf", "-1e999"].map(parse_float),
            [Some(f64::NEG_INFINITY); 2]
        );
        for text in ["nan", "-NaN"] {
            assert!(parse_float(text).is_some_and(f64::is_nan), "{text}");
        }
        assert_eq!(parse_float(" 1_0.5 "), Some(10.5));
        assert_eq!(parse_float("\u{663}\u{660}"), Some(30.0));
        assert_eq!(
            ["", "abc", "1__0", "0x10", "infin"].map(parse_float),
            [None; 5]
        );
        for text in infinite
            .into_iter()
            .chain(["-inf", "-1e999", "nan", "-NaN"])
        {
            assert_eq!(numeric(text), None, "{text}");
        }
    }
}
