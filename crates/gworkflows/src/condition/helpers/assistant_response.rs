//! `assistant_response_matches_any` (`assistant_response_matching.py`): the first fragment of
//! the assistant response a pattern matches outside cited spans. Offsets are code points, as in
//! Python, and every match slices the unmasked text.

use std::sync::LazyLock;

use gobby_core::admission::py_strip as python_strip;
use serde_json::Value as Json;

#[cfg(test)]
#[path = "assistant_response/tests.rs"]
mod tests;

/// Characters of the response scanned, counted in code points.
pub const SCAN_LIMIT: usize = 8000;

/// The fixed contrastive patterns; regex mode runs only these.
pub const CONTRASTIVE_PATTERNS: [&str; 3] = [
    r"\bnot\b\s+[^.!?\n,;:]{1,80}?,\s*\bnot\b\s+[^.!?\n,;:]{1,80}?,\s*\bbut\b\s+[^.!?\n]{1,120}",
    r"\bnot\b\s+[^.!?\n,;:]{1,120}?,\s*\bbut\b\s+[^.!?\n]{1,120}",
    r"\b(?!not\b)[A-Z0-9][^.!?\n,;:]{1,120}?,\s*\bnot\b\s+[^.!?\n]{1,120}",
];

/// Fenced blocks, inline code and double-quoted spans cite text instead of asserting it.
static CITED_SPAN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new("(?s)```.*?(?:```|\\z)|`[^`\\n]+`|\"[^\"\\n]*\"|“[^”\\n]*”")
        .expect("fixed cited-span pattern compiles")
});

/// `re.compile(pattern, re.IGNORECASE)` for each contrastive pattern; the third needs the
/// backtracking engine for its lookahead.
static CONTRASTIVE: LazyLock<Vec<fancy_regex::Regex>> = LazyLock::new(|| {
    CONTRASTIVE_PATTERNS
        .iter()
        .map(|pattern| {
            fancy_regex::Regex::new(&format!("(?i){pattern}"))
                .expect("fixed contrastive pattern compiles")
        })
        .collect()
});

const TEXT_KEYS: [&str; 10] = [
    "response",
    "assistant_response",
    "assistant_response_text",
    "prompt_response",
    "last_assistant_message",
    "last_assistant_content",
    "output",
    "message",
    "content",
    "log",
];
const NESTED_TEXT_KEYS: [&str; 5] = ["text", "content", "message", "response", "output"];
const VARIABLE_KEYS: [&str; 2] = ["last_assistant_response", "last_assistant_message"];

/// The assistant response from event data, else from session variables.
pub fn assistant_response_text(data: &Json, variables: &Json) -> String {
    let first = |source: &Json, keys: &[&str]| {
        keys.iter()
            .map(|key| coerce(source.get(key)))
            .map(|text| python_strip(&text).to_owned())
            .find(|text| !text.is_empty())
    };
    first(data, &TEXT_KEYS)
        .or_else(|| first(variables, &VARIABLE_KEYS))
        .unwrap_or_default()
}

fn coerce(value: Option<&Json>) -> String {
    let join = |parts: Vec<String>| parts.join("\n");
    match value {
        Some(Json::String(text)) => text.clone(),
        Some(Json::Array(items)) => join(
            items
                .iter()
                .map(|item| python_strip(&coerce(Some(item))).to_owned())
                .filter(|text| !text.is_empty())
                .collect(),
        ),
        Some(Json::Object(map)) => join(
            NESTED_TEXT_KEYS
                .iter()
                .map(|key| python_strip(&coerce(map.get(*key))).to_owned())
                .filter(|text| !text.is_empty())
                .collect(),
        ),
        _ => String::new(),
    }
}

/// A pattern argument as Python sees it: only `str` items take part.
pub enum Pattern<'p> {
    Text(&'p str),
    Other,
}

/// `first_response_match(text, patterns, regex)`.
pub fn first_response_match<'p>(
    text: &str,
    patterns: impl IntoIterator<Item = Pattern<'p>>,
    regex: bool,
) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let haystack: Vec<char> = text.chars().take(SCAN_LIMIT).collect();
    let masked = mask_cited_spans(&haystack);
    let slice = |start: usize, end: usize| -> String {
        haystack[start.min(haystack.len())..end.min(haystack.len())]
            .iter()
            .collect()
    };
    if !regex {
        let lowered: Vec<char> = masked
            .iter()
            .collect::<String>()
            .to_lowercase()
            .chars()
            .collect();
        for pattern in patterns {
            let Pattern::Text(pattern) = pattern else {
                continue;
            };
            if pattern.is_empty() {
                continue;
            }
            let needle: Vec<char> = pattern.to_lowercase().chars().collect();
            if let Some(index) = find(&lowered, &needle) {
                return Some(slice(index, index + pattern.chars().count()));
            }
        }
        return None;
    }
    let masked_text: String = masked.iter().collect();
    for pattern in patterns {
        let Pattern::Text(pattern) = pattern else {
            continue;
        };
        let Some(position) = CONTRASTIVE_PATTERNS
            .iter()
            .position(|fixed| *fixed == pattern)
        else {
            continue;
        };
        // A backtracking limit is Python's catastrophic search; the pattern is skipped there
        // only on `re.error`, so a runtime failure here is no match for this pattern.
        if let Ok(Some(found)) = CONTRASTIVE[position].find(&masked_text) {
            let start = masked_text[..found.start()].chars().count();
            let end = start + found.as_str().chars().count();
            return Some(slice(start, end));
        }
    }
    None
}

/// `_mask_cited_spans`: every non-newline character of a cited span becomes `x`.
fn mask_cited_spans(haystack: &[char]) -> Vec<char> {
    let text: String = haystack.iter().collect();
    let mut masked = haystack.to_vec();
    for span in CITED_SPAN.find_iter(&text) {
        let start = text[..span.start()].chars().count();
        for (offset, c) in span.as_str().chars().enumerate() {
            if c != '\n' {
                masked[start + offset] = 'x';
            }
        }
    }
    masked
}

/// `str.find` over code points.
fn find(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&start| haystack[start..].starts_with(needle))
}
