//! Compatibility guard for Python's detector TOML reader.

pub(super) fn check_python_dialect(_contents: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_python_dialect;

    #[test]
    fn python_dialect_refuses_unsupported_syntax() {
        for (source, expected) in [
            (r#"contains = ["a\x62"]"#, "TOML 1.1 string escape"),
            (r#"contains = ["a\e"]"#, "TOML 1.1 string escape"),
            (r#""\x61" = 1"#, "TOML 1.1 string escape"),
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
            ("\u{feff}x = 1", "TOML UTF-8 byte order mark"),
        ] {
            assert_eq!(
                check_python_dialect(source),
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
        ] {
            assert_eq!(check_python_dialect(source), Ok(()), "{source:?}");
        }
    }
}
