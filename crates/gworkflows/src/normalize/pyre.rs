//! Python `str` semantics that Rust's standard library draws differently.

/// Python's `str.splitlines()`: `\r\n` is one boundary, each other line boundary
/// Python recognizes ends a line, and a final empty piece is dropped.
pub(crate) fn py_splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if !is_line_boundary(ch) {
            continue;
        }
        lines.push(&text[start..index]);
        start = index + ch.len_utf8();
        if ch == '\r' && chars.next_if(|&(_, next)| next == '\n').is_some() {
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Python's `str.strip()` with no argument.
pub(crate) fn py_strip(text: &str) -> &str {
    text.trim_matches(py_isspace)
}

/// Python's `str.isspace()` for one character: Unicode `White_Space` plus the
/// information separators U+001C to U+001F.
pub(crate) fn py_isspace(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

fn is_line_boundary(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

#[cfg(test)]
mod tests {
    use super::{py_splitlines, py_strip};

    #[test]
    fn splitlines_matches_python_boundaries() {
        assert_eq!(py_splitlines(""), Vec::<&str>::new());
        assert_eq!(py_splitlines("a\r\nb\rc\nd"), ["a", "b", "c", "d"]);
        assert_eq!(py_splitlines("a\n\nb\n"), ["a", "", "b"]);
        assert_eq!(py_splitlines("a\r"), ["a"]);
        assert_eq!(py_splitlines("a\r\r\nb"), ["a", "", "b"]);
        assert_eq!(
            py_splitlines("a\u{0b}b\u{0c}c\u{1c}d\u{1d}e\u{1e}f\u{85}g\u{2028}h\u{2029}i"),
            ["a", "b", "c", "d", "e", "f", "g", "h", "i"]
        );
        assert_eq!(py_splitlines("a\u{1f}b"), ["a\u{1f}b"]);
    }

    #[test]
    fn strip_matches_python_whitespace() {
        assert_eq!(py_strip("\u{1f}\u{a0} a b\u{3000}\u{1c}"), "a b");
        assert_eq!(py_strip("\u{200b}a"), "\u{200b}a");
    }
}
