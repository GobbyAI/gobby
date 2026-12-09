use serde_json::json;

use super::{CONTRASTIVE_PATTERNS, Pattern, assistant_response_text, first_response_match};

fn texts(patterns: &[&'static str]) -> Vec<Pattern<'static>> {
    patterns
        .iter()
        .map(|pattern| Pattern::Text(pattern))
        .collect()
}

/// Each row is `first_response_match(text, patterns, regex)` under Python 3.13.
#[test]
fn first_response_match_follows_python() {
    let [both, but, not] = CONTRASTIVE_PATTERNS;
    for (text, patterns, regex, expected) in [
        (
            "This is not slow, not loud, but steady.",
            vec![both],
            true,
            Some("not slow, not loud, but steady"),
        ),
        (
            "not slow, but steady",
            vec![but],
            true,
            Some("not slow, but steady"),
        ),
        (
            "Speed matters, not polish here",
            vec![not],
            true,
            Some("Speed matters, not polish here"),
        ),
        ("This is not slow but steady.", vec![but], true, None),
        // A regex outside the fixed set never runs.
        ("not that, but this", vec!["not.*but"], true, None),
        ("We ship fast.", vec![not], true, None),
        ("Say `not x, but y` now", vec![but], true, None),
        // `str.lower` lengthens `İ`, so the found index slices one character later.
        ("İstanbul WORD", vec!["word"], false, Some("ORD")),
        ("ﬁle WORD", vec!["FILE"], false, None),
        ("x \"a\nb\" WORD", vec!["word"], false, Some("WORD")),
        ("```code word``` WORD", vec!["word"], false, Some("WORD")),
        ("```unclosed word", vec!["word"], false, None),
        ("“word” word", vec!["word"], false, Some("word")),
        ("", vec!["a"], false, None),
    ] {
        assert_eq!(
            first_response_match(text, texts(&patterns), regex)
                .expect("search completes")
                .as_deref(),
            expected,
            "{text:?} against {patterns:?}",
        );
    }
}

#[test]
fn non_text_and_empty_patterns_are_skipped() {
    let patterns = [Pattern::Other, Pattern::Text(""), Pattern::Text("B")];
    assert_eq!(
        first_response_match("abc", patterns, false)
            .expect("search completes")
            .as_deref(),
        Some("b")
    );
}

#[test]
fn response_text_prefers_event_data_then_variables() {
    let data = json!({"response": "  ", "output": [" first ", {"text": "second"}, 3]});
    assert_eq!(assistant_response_text(&data, &json!({})), "first\nsecond");
    let variables = json!({"last_assistant_message": " saved "});
    assert_eq!(assistant_response_text(&json!({}), &variables), "saved");
    assert_eq!(
        assistant_response_text(&json!({"log": {"other": "x"}}), &json!({})),
        ""
    );
}

/// Masking a long response with many cited spans stays linear in the text.
#[test]
fn many_cited_spans_mask_in_linear_time() {
    let text = "\"a\" ".repeat(400_000);
    let started = std::time::Instant::now();
    let found = first_response_match(&text, [Pattern::Text("zzz")], false);
    let elapsed = started.elapsed();
    assert_eq!(found, Ok(None));
    assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
}

/// A long near-miss pattern over a long response stays linear in the text.
#[test]
fn near_miss_pattern_finds_in_linear_time() {
    let text = "a".repeat(2_000_000);
    let needle = format!("{}b", "a".repeat(20_000));
    let started = std::time::Instant::now();
    let found = first_response_match(&text, [Pattern::Text(&needle)], false);
    let elapsed = started.elapsed();
    assert_eq!(found, Ok(None));
    assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
}
