//! Python `str` semantics the native config ports reproduce.

use std::fmt::Write;

use gobby_core::json::{Json, PYTHON, dumps};
use icu_casemap::CaseMapper;
use icu_locale_core::LanguageIdentifier;
use icu_properties::CodePointMapData;
use icu_properties::props::GeneralCategory;

/// Python's `str.casefold`: full Unicode case folding (`ß` folds to `ss`).
pub fn casefold(value: &str) -> String {
    CaseMapper::new().fold_string(value).to_string()
}

/// Python's `str.lower`: full Unicode lowercasing (`İ` lowers to `i̇`).
pub fn lower(value: &str) -> String {
    // The root locale: Python's mapping is language-independent.
    CaseMapper::new()
        .lowercase_to_string(value, &LanguageIdentifier::UNKNOWN)
        .to_string()
}

/// Python's `unicodedata.normalize("NFC", value)`.
pub fn nfc(value: &str) -> String {
    icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(value)
        .into_owned()
}

/// Python's `str.isspace` for one code point: Unicode `White_Space` plus the
/// information separators U+001C to U+001F, which Python counts as whitespace.
pub fn isspace(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

/// Python's `str.strip()` with no argument.
pub fn strip(value: &str) -> &str {
    value.trim_matches(isspace)
}

/// Python's `format(value, "g")`: six significant digits without trailing zeros.
pub fn format_g(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    // Rounding to six digits can raise the exponent, so it is read from the rounded text.
    let rounded = format!("{value:.5e}");
    let (mantissa, exponent) = rounded
        .split_once('e')
        .expect("the exponent format writes an e");
    let exponent: i32 = exponent.parse().expect("the exponent is an integer");
    let trimmed = |digits: &str| {
        digits
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    };
    match usize::try_from(5 - exponent) {
        // The fixed form always has a point to stop the trimming, except with no decimals.
        Ok(0) => format!("{value:.0}"),
        Ok(decimals) if exponent >= -4 => trimmed(&format!("{value:.decimals$}")),
        _ => {
            let sign = if exponent < 0 { '-' } else { '+' };
            format!("{}e{sign}{:02}", trimmed(mantissa), exponent.abs())
        }
    }
}

/// Python's `repr` of a string.
pub fn repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut output = String::with_capacity(value.len() + 2);
    output.push(quote);
    for character in value.chars() {
        match character {
            '\\' => output.push_str("\\\\"),
            '\t' => output.push_str("\\t"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            other if other == quote => {
                output.push('\\');
                output.push(other);
            }
            other if is_printable(other) => output.push(other),
            other => {
                let code = u32::from(other);
                // Writing to a String cannot fail.
                let _ = match code {
                    0..=0xff => write!(output, "\\x{code:02x}"),
                    0x100..=0xffff => write!(output, "\\u{code:04x}"),
                    _ => write!(output, "\\U{code:08x}"),
                };
            }
        }
    }
    output.push(quote);
    output
}

/// Python's `str()` of a value `json.loads` produced: a string is itself, and everything
/// else is its `repr` (`None`, `True`, `[1, 'a']`, `{'k': 2.5}`).
pub fn str_of(value: &Json) -> String {
    match value {
        Json::Str(text) => text.clone(),
        other => repr_of(other),
    }
}

fn repr_of(value: &Json) -> String {
    match value {
        Json::Null => "None".to_owned(),
        Json::Bool(true) => "True".to_owned(),
        Json::Bool(false) => "False".to_owned(),
        Json::Int(digits) => digits.clone(),
        // `json.dumps` writes a float with `float.__repr__`; a stored value is always finite.
        Json::Float(_) => dumps(value, PYTHON).expect("a stored float is finite"),
        Json::Str(text) => repr(text),
        Json::Array(items) => {
            let items: Vec<String> = items.iter().map(repr_of).collect();
            format!("[{}]", items.join(", "))
        }
        Json::Object(entries) => {
            let entries: Vec<String> = entries
                .iter()
                .map(|(key, item)| format!("{}: {}", repr(key), repr_of(item)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
    }
}

/// Python's `str.isprintable` for one code point: the space, and every code point
/// outside the categories `Cc`, `Cf`, `Cs`, `Co`, `Cn`, `Zl`, `Zp` and `Zs`.
fn is_printable(character: char) -> bool {
    if character == ' ' {
        return true;
    }
    !matches!(
        CodePointMapData::<GeneralCategory>::new().get(character),
        GeneralCategory::Control
            | GeneralCategory::Format
            | GeneralCategory::Surrogate
            | GeneralCategory::PrivateUse
            | GeneralCategory::Unassigned
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
            | GeneralCategory::SpaceSeparator
    )
}

#[cfg(test)]
mod tests {
    use gobby_core::json::Json;
    use serde_json::json;

    use super::{isspace, lower, repr, str_of, strip};

    #[test]
    fn str_of_matches_python_str_of_json_values() {
        // `str(json.loads(text))` under CPython 3.14.
        for (text, python) in [
            (json!("a b"), "a b"),
            (json!(null), "None"),
            (json!(false), "False"),
            (json!(7), "7"),
            (json!(1e-5), "1e-05"),
            (json!(1e16), "1e+16"),
            (json!(2.0), "2.0"),
            (json!(["it's", null, true]), "[\"it's\", None, True]"),
            (json!({"k": [1.5, "x"]}), "{'k': [1.5, 'x']}"),
        ] {
            assert_eq!(str_of(&Json::from(&text)), python, "{text}");
        }
    }

    #[test]
    fn isspace_matches_python_on_every_code_point() {
        // `[chr(c) for c in range(0x110000) if chr(c).isspace()]` under CPython 3.14.
        let python: Vec<u32> = [0x09..=0x0d, 0x1c..=0x20]
            .into_iter()
            .flatten()
            .chain([0x85, 0xa0, 0x1680])
            .chain(0x2000..=0x200a)
            .chain([0x2028, 0x2029, 0x202f, 0x205f, 0x3000])
            .collect();
        let native: Vec<u32> = (0..=0x10ffff)
            .filter_map(char::from_u32)
            .filter(|character| isspace(*character))
            .map(u32::from)
            .collect();
        assert_eq!(native, python);
    }

    #[test]
    fn strip_and_lower_match_python() {
        assert_eq!(strip("\u{3000} a b\u{1c}\u{85}"), "a b");
        assert_eq!(strip("\u{200b}x\u{200b}"), "\u{200b}x\u{200b}");
        assert_eq!(lower("İHIGH ΣΑΣ"), "i\u{307}high σας");
    }

    #[test]
    fn repr_matches_python_quoting_and_escapes() {
        assert_eq!(repr("a.b"), "'a.b'");
        assert_eq!(repr("it's"), "\"it's\"");
        assert_eq!(repr("'\""), "'\\'\"'");
        assert_eq!(repr("a\\b\t\n\r\u{7f}\u{0}"), "'a\\\\b\\t\\n\\r\\x7f\\x00'");
        assert_eq!(
            repr("é\u{a0}\u{200b}\u{e000}\u{10ffff}"),
            "'é\\xa0\\u200b\\ue000\\U0010ffff'"
        );
    }

    #[test]
    fn nfc_matches_python() {
        // `unicodedata.normalize("NFC", value)` under CPython 3.14.3.
        for (value, expected) in [
            ("cafe\u{301}", "caf\u{e9}"),
            ("caf\u{e9}", "caf\u{e9}"),
            ("\u{212b}", "\u{c5}"),
            ("\u{1100}\u{1161}", "\u{ac00}"),
            ("a\u{301}\u{316}", "\u{e1}\u{316}"),
        ] {
            assert_eq!(super::nfc(value), expected, "{value:?}");
        }
    }
}
