//! Pure commit history contract; DB and repository fixtures cover the service separately.

use super::AutoLinkResult;
use super::history::{link_by_history, task_refs};

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn auto_link_result_has_python_fields() {
    let mut result = AutoLinkResult::default();
    result
        .linked_tasks
        .insert("#12".to_owned(), strings(&["1234567"]));
    result.total_linked = 1;
    result.skipped = 2;
    result
        .skipped_refs
        .insert("#99".to_owned(), strings(&["abcdef0", "fedcba9"]));
    assert_eq!(
        serde_json::to_value(&result).expect("result serializes"),
        serde_json::json!({
            "linked_tasks": {"#12": ["1234567"]},
            "total_linked": 1,
            "skipped": 2,
            "skipped_refs": {"#99": ["abcdef0", "fedcba9"]},
        }),
    );
}

#[test]
fn commit_history_project_refs_match_python() {
    // commits.py:578-637: case-insensitive project tags, deduplicated references.
    let mut refs = task_refs(
        "[Example Project-#12] refs EXAMPLE PROJECT-#13 [example project-#12] [other-#8]",
        Some("example project"),
    );
    refs.sort();
    assert_eq!(refs, strings(&["#12", "#13"]));

    // Rows from tests/tasks/test_commits.py:56-198 (reference grammar,
    // project separators, multiline matching, filtering and false positives).
    let rows: &[(&str, Option<&str>, &[&str])] = &[
        ("Example-#42 Add feature", None, &["#42"]),
        (
            "IMPLEMENTS example-#1 and FIXES example-#2",
            None,
            &["#1", "#2"],
        ),
        (
            "Refs example-#1, refs example-#2, refs example-#3",
            None,
            &["#1", "#2", "#3"],
        ),
        (
            "[example-pro-#7]\nexample-pro-#8\nFixes example-pro-#9",
            Some("example-pro"),
            &["#7", "#8", "#9"],
        ),
        (
            "[example pro-#7]\nexample pro-#8\nFixes example pro-#9",
            Some("example pro"),
            &["#7", "#8", "#9"],
        ),
        ("[EXAMPLE-#1] Also refs other-#2", Some("example"), &["#1"]),
        ("Update docs/chapterexample-#1.md", None, &[]),
        ("[#123] Fixes #456 refs #789", None, &[]),
        ("[gt-abc123] gt-def456: Fixes gt-789xyz", None, &[]),
        // Python regex Unicode classes and ignore-case keyword spellings.
        ("équipe-#١٢", Some("ÉQUIPE"), &["#١٢"]),
        ("example-#1\u{0301}", Some("example"), &["#1"]),
        ("example-#1x", Some("example"), &[]),
        ("fıxes\u{001c}example-#2", Some("example"), &["#2"]),
    ];
    for (message, project, expected) in rows {
        assert_eq!(
            task_refs(message, *project),
            strings(expected),
            "{message:?}"
        );
    }
}

#[test]
fn commit_history_keeps_later_tip_match_python() {
    // commit_order.py:67-94: discovery of an older commit must not displace
    // the current tip, including when storage holds its full SHA.
    let previous = strings(&["abcdef0", "1234567890abcdef1234567890abcdef12345678"]);
    let history = strings(&["abcdef0", "fedcba9", "1234567"]);
    assert_eq!(
        link_by_history(&previous, "fedcba9", &history),
        strings(&[
            "abcdef0",
            "fedcba9",
            "1234567890abcdef1234567890abcdef12345678"
        ]),
    );
}
