//! Python `str` semantics the native config ports reproduce.

use std::fmt::Write;

use icu_casemap::CaseMapper;
use icu_properties::CodePointMapData;
use icu_properties::props::GeneralCategory;

/// Python's `str.casefold`: full Unicode case folding (`ß` folds to `ss`).
pub fn casefold(value: &str) -> String {
    CaseMapper::new().fold_string(value).to_string()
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
    use super::repr;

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
}
