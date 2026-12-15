//! Compatibility guard for Python's detector TOML reader.

use toml::{Table, Value};
use toml_parser::Source;
use toml_parser::lexer::TokenKind::{
    BasicString, Comma, Comment, LeftCurlyBracket, LeftSquareBracket, MlBasicString, Newline,
    RightCurlyBracket, RightSquareBracket, Whitespace,
};

pub(super) fn check_python_dialect(contents: &str, table: &Table) -> Result<(), String> {
    check_lexical_dialect(contents)?;
    table.values().try_for_each(check_value_dialect)
}

fn check_value_dialect(value: &Value) -> Result<(), String> {
    match value {
        Value::Datetime(datetime) => {
            if datetime.date.is_some_and(|date| date.year == 0) {
                return Err("TOML datetime year zero".to_owned());
            }
            if let Some(time) = datetime.time {
                match time.second {
                    None => return Err("TOML 1.1 time without seconds".to_owned()),
                    Some(60) => return Err("TOML datetime leap second".to_owned()),
                    _ => {}
                }
            }
            Ok(())
        }
        Value::Array(values) => values.iter().try_for_each(check_value_dialect),
        Value::Table(table) => table.values().try_for_each(check_value_dialect),
        _ => Ok(()),
    }
}

fn check_lexical_dialect(contents: &str) -> Result<(), String> {
    if contents.starts_with('\u{feff}') {
        return Err("TOML UTF-8 byte order mark".to_owned());
    }
    let mut containers = Vec::new();
    let mut previous = None;
    for token in Source::new(contents).lex() {
        let kind = token.kind();
        // An array inside an inline table can contain comments and newlines.
        // A nested inline table still applies its own entry restrictions.
        let inline_table = containers.last() == Some(&LeftCurlyBracket);
        match kind {
            BasicString | MlBasicString => {
                let span = token.span();
                let string = &contents.as_bytes()[span.start()..span.end()];
                if has_toml_11_escape(string) {
                    return Err("TOML 1.1 string escape".to_owned());
                }
            }
            Newline if inline_table => return Err("TOML 1.1 inline table newline".to_owned()),
            Comment if inline_table => return Err("TOML 1.1 inline table comment".to_owned()),
            Newline | Comment | Whitespace => continue,
            LeftCurlyBracket | LeftSquareBracket => containers.push(kind),
            RightCurlyBracket if inline_table && previous == Some(Comma) => {
                return Err("TOML 1.1 inline table trailing comma".to_owned());
            }
            RightCurlyBracket | RightSquareBracket => {
                containers.pop();
            }
            _ => {}
        }
        previous = Some(kind);
    }
    Ok(())
}

fn has_toml_11_escape(string: &[u8]) -> bool {
    let mut bytes = string.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte == b'\\' && matches!(bytes.next(), Some(b'x' | b'e')) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{check_lexical_dialect, check_python_dialect};

    fn accepts_toml(source: &str) -> bool {
        source
            .parse::<toml::Table>()
            .is_ok_and(|table| check_python_dialect(source, &table).is_ok())
    }

    #[test]
    fn python_dialect_refuses_local_time_without_seconds() {
        assert!(!accepts_toml("a = 07:32\n"));
    }

    #[test]
    fn python_dialect_refuses_offset_datetime_without_seconds() {
        assert!(!accepts_toml("a = 1979-05-27T07:32Z\n"));
    }

    #[test]
    fn python_dialect_refuses_leap_second() {
        assert!(!accepts_toml("a = 1979-05-27T07:32:60Z\n"));
    }

    #[test]
    fn python_dialect_refuses_year_zero() {
        assert!(!accepts_toml("a = 0000-01-01\n"));
    }

    #[test]
    fn python_dialect_refuses_empty_hexadecimal() {
        assert!(!accepts_toml("a = 0x\n"));
    }

    #[test]
    fn python_dialect_accepts_complete_datetime_and_hexadecimal() {
        assert!(accepts_toml("a = 1979-05-27 07:32:00\n"));
        assert!(accepts_toml("a = 0xff\n"));
    }

    #[test]
    fn python_dialect_checks_nested_datetime_values() {
        for value in [
            "07:32",
            "1979-05-27T07:32Z",
            "1979-05-27T07:32:60Z",
            "0000-01-01",
        ] {
            for source in [format!("a = [{value}]"), format!("a = {{ b = {value} }}")] {
                assert!(!accepts_toml(&source), "{source}");
            }
        }
        assert!(accepts_toml(
            "a = [{ b = 1979-05-27T07:32:00Z }, { b = 07:32:00 }]"
        ));
        assert!(accepts_toml("a = { b = 1979-05-27, c = '07:32' }"));
    }

    #[test]
    fn python_dialect_refuses_unsupported_syntax() {
        for (source, expected) in [
            (r#"contains = ["a\x62"]"#, "TOML 1.1 string escape"),
            (r#"contains = ["a\e"]"#, "TOML 1.1 string escape"),
            (r#""\x61" = 1"#, "TOML 1.1 string escape"),
            (r#"x = """a\x41""""#, "TOML 1.1 string escape"),
            (r#"x = """a\e""""#, "TOML 1.1 string escape"),
            (r#"["\x41"]"#, "TOML 1.1 string escape"),
            (r#"["\e"]"#, "TOML 1.1 string escape"),
            (
                "x = {\n  id = 'synthetic'\n}\n",
                "TOML 1.1 inline table newline",
            ),
            (
                "x = { # comment\n  id = 'synthetic'\n}\n",
                "TOML 1.1 inline table comment",
            ),
            (
                "x = { id = 'synthetic', }",
                "TOML 1.1 inline table trailing comma",
            ),
            ("x = { a = 1\n}", "TOML 1.1 inline table newline"),
            ("x = { a = 1,\n b = 2 }", "TOML 1.1 inline table newline"),
            ("x = { a = [{\n b = 1 }] }", "TOML 1.1 inline table newline"),
            ("\u{feff}x = 1", "TOML UTF-8 byte order mark"),
        ] {
            assert_eq!(
                check_lexical_dialect(source),
                Err(expected.to_owned()),
                "{source:?}"
            );
        }
    }

    #[test]
    fn python_dialect_accepts_legacy_strings_and_nested_values() {
        for source in [
            r#"contains = ["a\\x62", '\e', "\u0061"]"#,
            "x = { id = [\n # comment\n 'synthetic',\n] }\n# outside comment",
            "x = { value = '''first\nsecond''' }\n",
            "x = { a = { b = 'c' }, d = [1, 2,] }\n",
            "x = { a = [{ b = 1 },\n { b = 2 },] }\n",
            r#"# { "\x41" , }"#,
            r#"x = "{ , }""#,
        ] {
            assert_eq!(check_lexical_dialect(source), Ok(()), "{source:?}");
        }
    }
}
