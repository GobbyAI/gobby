//! Section body lines, Target inventories and path normalization, as Python's
//! `gobby.plans.semantic_lint` reads them.

use std::{collections::BTreeSet, sync::LazyLock};

use regex::Regex;

use crate::document::{PlanSection, split_plan_lines};

/// `str.isspace()`: Unicode whitespace plus the separators U+001C..U+001F.
pub(super) fn is_py_space(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\x1c'..='\x1f')
}

/// Python's `str` `\w`: letters, numbers and underscore. Combining marks, including the
/// Other_Alphabetic ones Rust's `char::is_alphanumeric` accepts, are not word characters.
pub(super) fn is_py_word(character: char) -> bool {
    static WORD: LazyLock<Regex> = LazyLock::new(|| regex(r"^[\p{L}\p{N}_]$"));
    WORD.is_match(character.encode_utf8(&mut [0; 4]))
}

pub(super) fn py_strip(text: &str) -> &str {
    text.trim_matches(is_py_space)
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid semantic lint pattern")
}

/// Python's `\s` inside a pattern.
macro_rules! py_ws {
    () => {
        r"[\s\x1c-\x1f]"
    };
}

static TARGET_LINE: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        "(?i)^",
        py_ws!(),
        "*Targets?",
        py_ws!(),
        "*:",
        py_ws!(),
        "*(.*)$"
    ))
});
static UNCHANGED_LINE: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        "^",
        py_ws!(),
        "*Consumers unchanged:",
        py_ws!(),
        "*(.*)$"
    ))
});
static ACCEPTANCE: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        "^",
        py_ws!(),
        r"*\*\*Acceptance:\*\*",
        py_ws!(),
        "*$"
    ))
});
static LOOSE_ACCEPTANCE: LazyLock<Regex> =
    LazyLock::new(|| regex(concat!("(?i)^", py_ws!(), "*Acceptance", py_ws!(), "*:")));
pub(super) static BULLET: LazyLock<Regex> =
    LazyLock::new(|| regex(concat!("^", py_ws!(), r"*(?:[-*+]|\d+[.)])", py_ws!(), "+")));
static FENCE: LazyLock<Regex> = LazyLock::new(|| regex(concat!("^", py_ws!(), "*(```|~~~)")));
pub(super) static BACKTICK: LazyLock<Regex> = LazyLock::new(|| regex(r"`([^`\n]+)`"));
static LINE_ANCHOR: LazyLock<Regex> = LazyLock::new(|| regex(r":\d+(?:-\d+)?$"));
/// Python's `(?<![\w.-])(?:...)(?![\w.-])`, with each lookaround written as one consumed
/// character (or a text edge) and the token in group 1. `[\p{L}\p{N}_.-]` is Python's
/// `[\w.-]`. Leftmost-first search tries the same token starts and alternatives in the same
/// order as Python's backtracking, and the `regex` engine never backtracks.
static PATH_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"(?:^|[^\p{L}\p{N}_.-])",
        r"((?:\.?[A-Za-z0-9_-]+/)+[A-Za-z0-9_.@+-]+",
        r"|[A-Za-z0-9_.@+-]+\.(?:py|md|yaml|yml|toml|json|jsonl|txt|ts|tsx|js|jsx|css|html|sql|sh|rs|go))",
        r"(?:[^\p{L}\p{N}_.-]|$)",
    ))
});

pub(super) const PRIMARY_TOKEN_SEPARATOR: &str = " \u{2014} ";

const KNOWN_FILE_SUFFIXES: [&str; 23] = [
    ".cjs", ".css", ".go", ".html", ".java", ".js", ".json", ".jsonl", ".jsx", ".md", ".mjs",
    ".php", ".py", ".rb", ".rs", ".sh", ".sql", ".toml", ".ts", ".tsx", ".txt", ".yaml", ".yml",
];

pub(super) fn is_target_line(line: &str) -> bool {
    TARGET_LINE.is_match(line)
}

pub(super) fn is_unchanged_line(line: &str) -> bool {
    UNCHANGED_LINE.is_match(line)
}

/// Each path token with its start, as Python's `finditer` yields them. Python resumes at the
/// token's end and its lookbehind reads the token's last character, so the next search starts
/// at that character; tokens are ASCII, so it is one byte back.
///
/// Progress: a token is at least three bytes, so each search starts after the previous
/// token's start and before its end, and every token starts at or after the previous end.
/// Work: the `regex` engine does not backtrack, so each search is linear in the bytes it
/// reads. Past its token a search reads only while a longer, higher-priority token from the
/// same start is still possible, and no token ends in those bytes: an end there would also
/// complete that longer token, which the search would have returned instead. The next search
/// crosses them once to reach a token that ends beyond them, so each byte is read by a bounded
/// number of searches and the scan is linear in `text`.
pub(super) fn path_tokens(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let token = PATH_TOKEN.captures_at(text, at)?.get(1)?;
        at = token.end() - 1;
        Some((token.start(), token.as_str()))
    })
}

/// The section's body lines, without its heading, its kind marker and, when `skip_fenced`,
/// fenced blocks; with `before_acceptance`, only the lines before `**Acceptance:**`.
pub fn section_body_lines<'a>(
    lines: &[&'a str],
    section: &PlanSection<'_>,
    before_acceptance: bool,
    skip_fenced: bool,
) -> Vec<&'a str> {
    let (start, end) = section.source_span;
    let end = end.min(lines.len());
    let raw = lines.get(start..end).unwrap_or_default();
    let mut body = Vec::new();
    let mut in_fence = false;
    for &line in raw {
        let stripped = py_strip(line);
        if FENCE.is_match(stripped) {
            in_fence = !in_fence;
            if skip_fenced {
                continue;
            }
        }
        if skip_fenced && in_fence {
            continue;
        }
        if stripped.starts_with("`kind:") && stripped.ends_with('`') {
            continue;
        }
        if before_acceptance && ACCEPTANCE.is_match(stripped) {
            break;
        }
        body.push(line);
    }
    body
}

/// The header content and continuation lines of each Target/Targets block.
pub fn target_block_lines<'a>(lines: &[&'a str], section: &PlanSection<'_>) -> Vec<&'a str> {
    inventory_lines(
        &section_body_lines(lines, section, true, true),
        &TARGET_LINE,
    )
}

/// The header content and continuation lines of each `Consumers unchanged:` block.
pub fn unchanged_block_lines<'a>(lines: &[&'a str], section: &PlanSection<'_>) -> Vec<&'a str> {
    inventory_lines(
        &section_body_lines(lines, section, true, true),
        &UNCHANGED_LINE,
    )
}

fn inventory_lines<'a>(body: &[&'a str], header: &Regex) -> Vec<&'a str> {
    let mut found = Vec::new();
    let mut index = 0;
    while index < body.len() {
        let Some(rest) = header
            .captures(body[index])
            .and_then(|captures| captures.get(1))
        else {
            index += 1;
            continue;
        };
        let rest = py_strip(rest.as_str());
        if !rest.is_empty() {
            found.push(rest);
        }
        index += 1;
        while let Some(&candidate) = body.get(index) {
            let stripped = py_strip(candidate);
            if stripped.is_empty()
                || TARGET_LINE.is_match(candidate)
                || UNCHANGED_LINE.is_match(candidate)
                || ACCEPTANCE.is_match(candidate)
                || LOOSE_ACCEPTANCE.is_match(candidate)
                || stripped.starts_with('#')
                || stripped.starts_with("`kind:")
                || !(BULLET.is_match(candidate) || candidate.contains(['`', '/']))
            {
                break;
            }
            found.push(candidate);
            index += 1;
        }
    }
    found
}

/// Normalized paths named in the section's Target/Targets inventory.
pub fn collect_target_inventory(lines: &[&str], section: &PlanSection<'_>) -> BTreeSet<String> {
    target_block_lines(lines, section)
        .into_iter()
        .flat_map(find_target_paths_in_text)
        .collect()
}

/// The primary path of each inventory entry: its first backticked span, else its first
/// comma-separated token, ignoring anything after `" — "`.
pub fn collect_strict_target_inventory(
    lines: &[&str],
    section: &PlanSection<'_>,
) -> BTreeSet<String> {
    target_block_lines(lines, section)
        .into_iter()
        .filter_map(primary_target_path)
        .collect()
}

pub(super) fn primary_target_path(line: &str) -> Option<String> {
    let entry = before_separator(line);
    if let Some(ticked) = BACKTICK
        .captures(entry)
        .and_then(|captures| captures.get(1))
    {
        return normalize_target_path(ticked.as_str());
    }
    let unbulleted = BULLET.replacen(entry, 1, "");
    normalize_target_path(unbulleted.split(',').next().unwrap_or_default())
}

/// A task description's Targets entries, skipping fenced examples as plans do.
pub fn description_target_lines(description: &str) -> Vec<&str> {
    let mut kept = Vec::new();
    let mut in_fence = false;
    for line in split_plan_lines(description) {
        if FENCE.is_match(py_strip(line)) {
            in_fence = !in_fence;
        } else if !in_fence {
            kept.push(line);
        }
    }
    inventory_lines(&kept, &TARGET_LINE)
}

/// Paths named in a task description's Targets, read with the plan inventory grammar.
/// As in Python, fenced blocks are read too.
pub fn collect_description_target_inventory(description: &str) -> BTreeSet<String> {
    inventory_lines(&split_plan_lines(description), &TARGET_LINE)
        .into_iter()
        .flat_map(find_target_paths_in_text)
        .collect()
}

fn before_separator(text: &str) -> &str {
    text.split(PRIMARY_TOKEN_SEPARATOR)
        .next()
        .unwrap_or_default()
}

/// Concrete Target entries in one inventory line, without the prose suffix allow-list.
pub fn find_target_paths_in_text(text: &str) -> BTreeSet<String> {
    let entry = before_separator(text);
    let ticked = BACKTICK
        .captures_iter(entry)
        .filter_map(|captures| captures.get(1).map(|span| span.as_str().to_owned()));
    let parts = entry
        .split(',')
        .map(|part| BULLET.replacen(part, 1, "").into_owned());
    ticked
        .chain(parts)
        .filter_map(|candidate| normalize_target_path(&candidate))
        .collect()
}

/// Normalize an explicitly declared repository path, extensionless files included.
pub fn normalize_target_path(value: &str) -> Option<String> {
    let candidate = py_strip(value)
        .trim_matches(['`', '\'', '"'])
        .trim_end_matches(['.', ',', ';', ':', ')'])
        .replace('\\', "/");
    let candidate = LINE_ANCHOR.replace(&candidate, "");
    let candidate = candidate.split("::").next().unwrap_or_default();
    if candidate.is_empty()
        || candidate.contains(':')
        || candidate.chars().any(is_py_space)
        || candidate.starts_with('/')
    {
        return None;
    }
    // `str(PurePosixPath(candidate))`: empty and `.` segments collapse.
    let parts = candidate
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>();
    let name = parts.last().copied().unwrap_or_default();
    let suffix = suffix(name);
    if parts.contains(&"..")
        || name.is_empty()
        || (name == suffix && KNOWN_FILE_SUFFIXES.contains(&suffix.as_str()))
    {
        return None;
    }
    let path = parts.join("/");
    Some(if candidate.ends_with('/') {
        format!("{path}/")
    } else {
        path
    })
}

/// Concrete file paths in Markdown or prose: backticked spans, then bare path tokens.
pub fn find_file_paths_in_text(text: &str) -> BTreeSet<String> {
    let ticked = BACKTICK
        .captures_iter(text)
        .filter_map(|captures| captures.get(1).map(|span| span.as_str()));
    ticked
        .chain(path_tokens(text).map(|(_, path)| path))
        .filter_map(normalize_file_path)
        .collect()
}

/// Normalize a prose artifact reference to a comparable file path.
pub fn normalize_file_path(value: &str) -> Option<String> {
    let candidate = py_strip(value)
        .trim_matches(['`', '\''])
        .trim_matches('"')
        .trim_end_matches(['.', ',', ';', ':', ')']);
    let candidate = LINE_ANCHOR.replace(candidate, "");
    if candidate.is_empty()
        || candidate.contains("://")
        || candidate.contains(' ')
        || candidate.starts_with('#')
    {
        return None;
    }
    let candidate = candidate.split("::").next().unwrap_or_default();
    if candidate.contains(':') && !candidate.contains('/') {
        return None;
    }
    let suffix = suffix(candidate);
    if candidate.rsplit('/').next() == Some(suffix.as_str()) {
        // A bare extension such as `.tsx` names a file type, not a file.
        return None;
    }
    let known = KNOWN_FILE_SUFFIXES.contains(&suffix.as_str());
    if candidate.contains('/') && candidate.ends_with('/') {
        return None;
    }
    known.then(|| candidate.to_owned())
}

/// Python's `_suffix`: everything from the last `.` of the whole path, lowercased.
pub(super) fn suffix(path: &str) -> String {
    path.rfind('.')
        .map_or_else(String::new, |index| path[index..].to_lowercase())
}
