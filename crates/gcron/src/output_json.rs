use std::io::{self, Read};

pub(super) fn indicates_failure(_stream: impl Read) -> io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INLINE_BUDGET: usize = 1_048_576;

    #[test]
    fn oversized_json_can_report_failure() -> io::Result<()> {
        let output = format!(
            r#"{{"padding":"{}","ok":false}}"#,
            "x".repeat(INLINE_BUDGET)
        );
        assert!(indicates_failure(output.as_bytes())?);
        Ok(())
    }

    #[test]
    fn oversized_non_json_stays_successful_text() -> io::Result<()> {
        let output = "x".repeat(INLINE_BUDGET + 1);
        assert!(!indicates_failure(output.as_bytes())?);
        Ok(())
    }

    #[test]
    fn bytes_after_oversized_json_make_the_whole_stream_text() -> io::Result<()> {
        let output = format!(
            r#"{{"ok":false,"padding":"{}"}} suffix"#,
            "x".repeat(INLINE_BUDGET)
        );
        assert!(!indicates_failure(output.as_bytes())?);
        Ok(())
    }

    #[test]
    fn oversized_json_follows_python_for_nonfinite_values_and_whitespace() -> io::Result<()> {
        let padding = "x".repeat(INLINE_BUDGET);
        for value in ["NaN", "Infinity", "-Infinity"] {
            let output = format!(
                "\u{2003}\t{{\"large\":\"{padding}\",\"number\":{value},\"ok\":false}}\n\u{2003}"
            );
            assert!(
                indicates_failure(output.as_bytes())?,
                "Python accepts {value} and outer whitespace"
            );
        }
        Ok(())
    }

    #[test]
    fn oversized_json_uses_the_last_duplicate_key() -> io::Result<()> {
        let padding = "x".repeat(INLINE_BUDGET);
        let failed = format!(r#"{{"ok":true,"padding":"{padding}","ok":false}}"#);
        let completed = format!(r#"{{"ok":false,"padding":"{padding}","ok":true}}"#);
        assert!(indicates_failure(failed.as_bytes())?);
        assert!(!indicates_failure(completed.as_bytes())?);
        Ok(())
    }

    #[test]
    fn unmatchably_large_keys_and_status_values_still_allow_classification() -> io::Result<()> {
        let huge = "x".repeat(INLINE_BUDGET);
        let output = format!(r#"{{"{huge}":false,"status":"{huge}","\u006f\u006b":false}}"#);
        assert!(indicates_failure(output.as_bytes())?);
        Ok(())
    }
}
