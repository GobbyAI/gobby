//! `assistant_response_matches_any` (`assistant_response_matching.py`): the first fragment of
//! the assistant response a pattern matches outside cited spans. Offsets are code points, as in
//! Python, and every match slices the unmasked text.

use std::sync::LazyLock;

use gobby_core::admission::py_strip as python_strip;
use serde_json::Value as Json;

#[cfg(test)]
#[path = "assistant_response/tests.rs"]
mod tests;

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

/// Backtracking steps one contrastive find may take over a response of `chars` code points:
/// 1,024 per code point, at least fancy-regex's default 1,000,000 and at most 2,000,000.
///
/// Debug builds measured 477 ms for about 0.5M steps and 5.78 s for 2,000,000 steps under
/// load; the release cost is unmeasured (docs/port/record.md, D33). Ordinary prose costs about 10
/// backtracks per code point, so the ceiling covers about 200,000 code points of it.
fn backtrack_limit(chars: usize) -> usize {
    chars.saturating_mul(1_024).clamp(1_000_000, 2_000_000)
}

/// A contrastive find ran past its backtrack limit or failed at run time.
#[derive(Debug, PartialEq, Eq)]
pub struct SearchFailed;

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

/// `first_response_match(text, patterns, regex)` over the whole text (D33: Python scans its
/// first 8,000 code points).
///
/// In regex mode each fixed contrastive pattern runs at most once, under
/// [`backtrack_limit`]; a find past it is [`SearchFailed`] (Python runs on).
pub fn first_response_match<'p>(
    text: &str,
    patterns: impl IntoIterator<Item = Pattern<'p>>,
    regex: bool,
) -> Result<Option<String>, SearchFailed> {
    if text.is_empty() {
        return Ok(None);
    }
    let haystack: Vec<char> = text.chars().collect();
    let masked = mask_cited_spans(&haystack);
    let slice = |start: usize, end: usize| -> String {
        haystack[start.min(haystack.len())..end.min(haystack.len())]
            .iter()
            .collect()
    };
    if !regex {
        let lowered = masked.iter().collect::<String>().to_lowercase();
        for pattern in patterns {
            let Pattern::Text(pattern) = pattern else {
                continue;
            };
            if pattern.is_empty() {
                continue;
            }
            // `str::find` is linear in the text; a UTF-8 match starts on a code point.
            if let Some(byte) = lowered.find(&pattern.to_lowercase()) {
                let index = lowered[..byte].chars().count();
                return Ok(Some(slice(index, index + pattern.chars().count())));
            }
        }
        return Ok(None);
    }
    let masked_text: String = masked.iter().collect();
    let limit = backtrack_limit(haystack.len());
    let mut tried = [false; CONTRASTIVE_PATTERNS.len()];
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
        // A repeat of a pattern that already found nothing finds nothing again.
        if std::mem::replace(&mut tried[position], true) {
            continue;
        }
        // `re.compile(pattern, re.IGNORECASE)`; the third pattern needs the backtracking
        // engine for its lookahead, and fancy-regex runs the other two on the linear one.
        let contrastive = fancy_regex::RegexBuilder::new(&format!("(?i){pattern}"))
            .backtrack_limit(limit)
            .build()
            .expect("fixed contrastive pattern compiles");
        if let Some(found) = contrastive.find(&masked_text).map_err(|_| SearchFailed)? {
            let start = masked_text[..found.start()].chars().count();
            let end = start + found.as_str().chars().count();
            return Ok(Some(slice(start, end)));
        }
    }
    Ok(None)
}

/// `_mask_cited_spans`: every non-newline character of a cited span becomes `x`.
fn mask_cited_spans(haystack: &[char]) -> Vec<char> {
    let text: String = haystack.iter().collect();
    let mut masked = haystack.to_vec();
    // Code points before the current span, counted on from the previous one: linear in the text.
    let (mut start, mut counted_to) = (0, 0);
    for span in CITED_SPAN.find_iter(&text) {
        start += text[counted_to..span.start()].chars().count();
        counted_to = span.start();
        for (offset, c) in span.as_str().chars().enumerate() {
            if c != '\n' {
                masked[start + offset] = 'x';
            }
        }
    }
    masked
}
