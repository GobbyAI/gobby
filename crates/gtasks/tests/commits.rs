//! Pure commit history contract; DB and repository fixtures cover the service separately.

use super::history::{link_by_history, task_refs};

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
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
}

#[test]
fn commit_history_keeps_later_tip_match_python() {
    // commit_order.py:67-94: discovery of an older commit must not displace
    // the current tip, including when storage holds its full SHA.
    let previous = strings(&["abcdef0", "1234567890abcdef1234567890abcdef12345678"]);
    let history = strings(&["abcdef0", "fedcba9", "1234567"]);
    assert_eq!(
        link_by_history(&previous, "fedcba9", &history),
        strings(&["abcdef0", "fedcba9", "1234567890abcdef1234567890abcdef12345678"]),
    );
}
