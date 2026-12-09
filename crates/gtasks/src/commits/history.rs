//! Git history and commit reference ordering.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

// Python's `\w` is Unicode alphanumeric plus underscore. Its whitespace also
// recognizes U+001C–U+001F; Rust's Unicode Perl classes differ on both points.
const PROJECT: &str = r"([\p{L}\p{N}_]+(?:[ -][\p{L}\p{N}_]+)*)";
const SPACE: &str = r"[\s\x1c-\x1f]";

static TASK_PATTERNS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        format!(r"\[{PROJECT}-#(\d+)\]"),
        format!(r"(?m)(?:^|{SPACE}){PROJECT}-#(\d+)"),
        format!(r"(?i)(?:[iİı]mplements|f[iİı]xes|closes|refs){SPACE}+{PROJECT}-#(\d+)"),
    ]
    .map(|pattern| Regex::new(&pattern).expect("constant task-reference pattern"))
});

static WORD_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}_]").expect("constant Python word class"));

/// Return the unique task references for the requested project.
pub(super) fn task_refs(subject: &str, project: Option<&str>) -> Vec<String> {
    let project = project
        .filter(|name| !name.is_empty())
        .map(str::to_lowercase);
    let mut refs = BTreeSet::new();
    for (index, pattern) in TASK_PATTERNS.iter().enumerate() {
        for captures in pattern.captures_iter(subject) {
            let (_, [found_project, number]) = captures.extract();
            // The standalone pattern ends in Python's zero-width `\b`. The
            // Rust engine's `\b` treats additional characters as words.
            if index == 1
                && captures
                    .get(2)
                    .is_some_and(|digits| WORD_START.is_match(&subject[digits.end()..]))
            {
                continue;
            }
            if project
                .as_ref()
                .is_none_or(|name| found_project.to_lowercase() == *name)
            {
                refs.insert(format!("#{number}"));
            }
        }
    }
    refs.into_iter().collect()
}

/// Compare the stored abbreviation with a full object id (`commit_order.py:19-24`).
pub(super) fn same_commit(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
        || (left.len().min(right.len()) >= 7
            && left
                .as_bytes()
                .iter()
                .zip(right.as_bytes())
                .all(|(l, r)| l.eq_ignore_ascii_case(r)))
}

/// Keep the newest linked commit at the tip when an older commit is discovered.
pub(super) fn link_by_history(linked: &[String], commit: &str, history: &[String]) -> Vec<String> {
    let mut next = linked.to_vec();
    if !next.iter().any(|sha| same_commit(sha, commit)) {
        next.push(commit.to_owned());
    }
    if let Some(tip) = linked.last()
        && let Some(position) = history.iter().position(|sha| sha == commit)
        && let Some(tip_position) = history.iter().position(|sha| same_commit(sha, tip))
        && tip_position > position
        && let Some(index) = next.iter().position(|sha| same_commit(sha, tip))
    {
        let tip = next.remove(index);
        next.push(tip);
    }
    next
}
