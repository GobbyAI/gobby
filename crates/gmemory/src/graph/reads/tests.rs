use super::preview;

/// Cards collapse whitespace as Python's `str.split()` does, which also splits on the
/// information separators U+001C..U+001F.
#[test]
fn preview_collapses_python_whitespace() {
    assert_eq!(
        preview("a\u{1f}b\u{1c}\u{1d}c  \u{1e} d\u{1f}"),
        Some("a b c d".to_owned())
    );
    assert_eq!(preview("\u{1c}\u{1f}"), None);
}

/// A card keeps 200 characters whole and cuts longer content to 199 plus an ellipsis,
/// counting characters rather than bytes and trimming the cut's trailing space.
#[test]
fn preview_cuts_at_python_card_length() {
    let whole = "x".repeat(200);
    assert_eq!(preview(&whole), Some(whole.clone()));
    assert_eq!(
        preview(&"y".repeat(201)),
        Some(format!("{}…", "y".repeat(199)))
    );
    let spaced = format!("{} {}", "z".repeat(198), "w".repeat(10));
    assert_eq!(preview(&spaced), Some(format!("{}…", "z".repeat(198))));
    assert_eq!(
        preview(&"é".repeat(201)),
        Some(format!("{}…", "é".repeat(199)))
    );
    assert_eq!(preview(&"é".repeat(200)), Some("é".repeat(200)));
}
