//! The per-section target-coverage and table-row-decomposition lints.

use std::{
    collections::{BTreeSet, HashSet},
    sync::LazyLock,
};

use regex::Regex;

use super::{
    SemanticLintDetails, SemanticLintIssue,
    inventory::{
        BACKTICK, collect_target_inventory, is_py_word, is_target_line, is_unchanged_line,
        normalize_file_path, path_tokens, py_strip, section_body_lines, unchanged_block_lines,
    },
};
use crate::document::{PlanAcceptanceItem, PlanArtifactKind, PlanSection};

/// The keyword of Python's `\b(?:file|behavior)\s*:\s*(?:`([^`]+)`|([^\s,.;)]+))`,
/// case-insensitive; `[iıİ]` is how Python's case folding matches `i`. The leading `\b` is
/// checked against Python's word characters by [`python_word_start`].
static ARTIFACT_KEYWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)f[iıİ]le|behav[iıİ]or").expect("valid artifact keyword pattern")
});
/// The keyword and colon, anchored at a keyword start.
static ARTIFACT_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:f[iıİ]le|behav[iıİ]or)[\s\x1c-\x1f]*:[\s\x1c-\x1f]*")
        .expect("valid artifact head pattern")
});
/// The bare value, anchored after the colon.
static ARTIFACT_BARE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^\s\x1c-\x1f,.;)]+").expect("valid artifact value pattern"));
/// `\b(add|...|wire)\b`, case-insensitive; both boundaries are checked by
/// [`python_word_start`] and [`python_word_end`].
static CHANGE_INTENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)add|create|delete|ed[iıİ]t|expose|extract|[iıİ]mplement|mod[iıİ]fy|move|",
        r"refactor|reg[iıİ]ster|remove|rename|replace|spl[iıİ]t|touch|update|w[iıİ]re",
    ))
    .expect("valid change intent pattern")
});
static TABLE_SEPARATOR_CELL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^:?-{3,}:?$").expect("valid table separator pattern"));

const WORK_TABLE_HEADERS: [&str; 25] = [
    "work",
    "task",
    "tasks",
    "item",
    "items",
    "change",
    "changes",
    "deliverable",
    "deliverables",
    "implementation",
    "area",
    "component",
    "components",
    "file",
    "files",
    "module",
    "modules",
    "notes",
    "owner",
    "scope",
    "status",
    "step",
    "steps",
    "target",
    "targets",
];

const TARGET_COVERAGE_REMEDY: &str = "Inventory entries must directly follow the \
     Target/Targets line with no blank line between them \u{2014} a blank line ends the block, \
     so bullets after it are not read as targets. A mentioned path containing '/' must match \
     a target entry exactly; a bare filename matches any target sharing that basename. See \
     docs/contracts/plan-coverage.md, 'Target Inventory'.";

fn python_word_start(text: &str, start: usize) -> bool {
    !text[..start].chars().next_back().is_some_and(is_py_word)
}

fn python_word_end(text: &str, end: usize) -> bool {
    !text[end..].chars().next().is_some_and(is_py_word)
}

/// The end of the first match of Python's `\b(add|...|wire)\b` in `text`. Every verb is ASCII
/// letters, so a match that fails a boundary leaves no other start inside it.
fn first_change_intent_end(text: &str) -> Option<usize> {
    CHANGE_INTENT
        .find_iter(text)
        .find(|found| python_word_start(text, found.start()) && python_word_end(text, found.end()))
        .map(|found| found.end())
}

/// Paths in `text` with a change verb earlier on the same line. Python searches
/// `text[:start]` once per candidate; one search of the line gives the same answer, because a
/// candidate starts at a backtick or after a character outside `[\w.-]`, so no verb spans its
/// start and the boundary after a verb ending there reads the same character.
fn change_intent_file_paths(text: &str) -> BTreeSet<String> {
    let Some(intent_end) = first_change_intent_end(text) else {
        return BTreeSet::new();
    };
    let ticked = BACKTICK.captures_iter(text).filter_map(|captures| {
        let whole = captures.get(0)?;
        Some((whole.start(), captures.get(1)?.as_str()))
    });
    ticked
        .chain(path_tokens(text))
        .filter(|&(start, _)| start >= intent_end)
        .filter_map(|(_, path)| normalize_file_path(path))
        .collect()
}

/// The value of the artifact reference whose keyword starts at `start`, and the byte where the
/// reference ends; `None` when Python's pattern does not match there. The ticked value runs to
/// the next backtick, which exists only before `last_backtick`.
fn artifact_reference_at(
    prose: &str,
    start: usize,
    last_backtick: Option<usize>,
) -> Option<(&str, usize)> {
    let value = start + ARTIFACT_HEAD.find(&prose[start..])?.end();
    if prose[value..].starts_with('`') && last_backtick.is_some_and(|tick| tick > value) {
        let close = value + 1 + prose[value + 1..].find('`')?;
        if close > value + 1 {
            return Some((&prose[value + 1..close], close + 1));
        }
    }
    let bare = ARTIFACT_BARE.find(&prose[value..])?;
    Some((bare.as_str(), value + bare.end()))
}

/// Python's `finditer` over `\b(?:file|behavior)\s*:\s*(...)`. Each keyword start is tried in
/// order; one that fails the word boundary or the pattern is skipped and the scan resumes one
/// character later, and a match resumes the scan at its end. Every step moves forward, and
/// beyond where the scan resumes it reads at most one keyword and the whitespace after it, so
/// the scan is linear in `prose`.
fn artifact_reference_paths(prose: &str) -> impl Iterator<Item = String> + '_ {
    let last_backtick = prose.rfind('`');
    let mut position = 0;
    std::iter::from_fn(move || {
        while let Some(keyword) = ARTIFACT_KEYWORD.find_at(prose, position) {
            let start = keyword.start();
            let reference = python_word_start(prose, start)
                .then(|| artifact_reference_at(prose, start, last_backtick))
                .flatten();
            let Some((value, end)) = reference else {
                position = start + prose[start..].chars().next().map_or(1, char::len_utf8);
                continue;
            };
            position = end;
            return Some(normalize_file_path(value));
        }
        None
    })
    .flatten()
}

fn mentioned_paths(
    lines: &[&str],
    section: &PlanSection<'_>,
    acceptance_items: &[PlanAcceptanceItem<'_>],
) -> BTreeSet<String> {
    // A set, as in Python: one text-equality lookup per body line.
    let unchanged: HashSet<&str> = unchanged_block_lines(lines, section).into_iter().collect();
    let mut paths = BTreeSet::new();
    for line in section_body_lines(lines, section, true, true) {
        if is_target_line(line) || is_unchanged_line(line) || unchanged.contains(&line) {
            continue;
        }
        paths.extend(change_intent_file_paths(line));
    }
    for item in acceptance_items {
        if matches!(
            item.artifact_kind,
            PlanArtifactKind::File | PlanArtifactKind::Behavior
        ) {
            paths.extend(normalize_file_path(&item.artifact_ref));
        }
        paths.extend(artifact_reference_paths(&item.prose));
    }
    paths
}

/// Python's check: the exact path is a target, or a bare file name is some target's last
/// segment. The last segments are collected once per section, so each path is one lookup.
fn path_covered_by_targets(path: &str, targets: &BTreeSet<String>, names: &HashSet<&str>) -> bool {
    targets.contains(path) || (!path.contains('/') && names.contains(path))
}

/// Concrete paths the deliverable body (after a change verb) or its file and behavior
/// acceptance references mention but its Target/Targets inventory leaves out.
pub fn lint_target_coverage(
    lines: &[&str],
    section: &PlanSection<'_>,
    acceptance_items: &[PlanAcceptanceItem<'_>],
) -> Option<SemanticLintIssue> {
    let targets = collect_target_inventory(lines, section);
    let names: HashSet<&str> = targets
        .iter()
        .filter_map(|target| target.rsplit('/').next())
        .collect();
    let missing = mentioned_paths(lines, section, acceptance_items)
        .into_iter()
        .filter(|path| !path_covered_by_targets(path, &targets, &names))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return None;
    }
    Some(SemanticLintIssue {
        code: "target-coverage",
        section_id: section.section_id.to_owned(),
        line: Some(section.source_span.0),
        message: format!(
            "concrete file paths are mentioned in the deliverable body or acceptance refs but \
             missing from Target/Targets: {}. {TARGET_COVERAGE_REMEDY}",
            missing.join(", ")
        ),
        details: SemanticLintDetails::TargetCoverage {
            missing_paths: missing,
            targets: targets.into_iter().collect(),
        },
    })
}

/// More work-table data rows before `**Acceptance:**` than acceptance items.
pub fn lint_table_row_decomposition(
    lines: &[&str],
    section: &PlanSection<'_>,
    acceptance_items: &[PlanAcceptanceItem<'_>],
) -> Option<SemanticLintIssue> {
    let rows = work_table_data_row_count(&section_body_lines(lines, section, true, true));
    let acceptance = acceptance_items.len();
    if rows <= acceptance {
        return None;
    }
    let missing = rows - acceptance;
    Some(SemanticLintIssue {
        code: "table-row-decomposition",
        section_id: section.section_id.to_owned(),
        line: Some(section.source_span.0),
        message: format!(
            "work-item table data-row count exceeds acceptance-item count ({rows} rows, \
             {acceptance} acceptance items, missing rows: {missing})"
        ),
        details: SemanticLintDetails::TableRowDecomposition {
            table_data_rows: rows,
            acceptance_items: acceptance,
            missing_rows: missing,
        },
    })
}

fn work_table_data_row_count(lines: &[&str]) -> usize {
    let mut total = 0;
    let mut index = 0;
    while index + 1 < lines.len() {
        let header = lines[index];
        if !header.contains('|') || !is_table_separator(lines[index + 1]) {
            index += 1;
            continue;
        }
        let data_rows = lines[index + 2..]
            .iter()
            .take_while(|line| line.contains('|') && !py_strip(line).is_empty())
            .count();
        if data_rows > 0 && is_work_table(header) {
            total += data_rows;
        }
        index += 2 + data_rows;
    }
    total
}

fn table_cells(line: &str) -> impl Iterator<Item = &str> {
    py_strip(line).trim_matches('|').split('|').map(py_strip)
}

fn is_work_table(header: &str) -> bool {
    table_cells(header).any(|cell| WORK_TABLE_HEADERS.contains(&cell.to_lowercase().as_str()))
}

fn is_table_separator(line: &str) -> bool {
    table_cells(line).all(|cell| TABLE_SEPARATOR_CELL.is_match(cell))
}
