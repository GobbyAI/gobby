//! Symbol-scoped target parsing for plan Targets blocks, ported from Python's
//! `gobby.plans.symbol_targets`. This module holds the pure-text half: target references,
//! issue codes and the result envelope. `scope` resolves the validation scope and declares the
//! index reads; `file_targets` checks one file's targets against them; `consumer_coverage`
//! finds consumers of exact targets that the plan leaves out; `compose` runs every stage;
//! `hub_index` implements the index reads over the hub.

mod compose;
mod consumer_coverage;
mod file_targets;
mod hub_index;
mod scope;

use std::{collections::HashMap, sync::LazyLock};

pub use compose::{SymbolValidationOptions, validate_symbol_targets};
pub use consumer_coverage::{
    consumer_coverage_skip_reason, consumer_coverage_skipped, validate_consumer_coverage,
};
pub use file_targets::validate_file_targets;
pub use hub_index::HubSymbolIndex;
pub use scope::{
    ContextValue, IndexReadError, IndexedFile, IndexedProject, IndexedSymbol, ProjectContext,
    SymbolIndexStorage, SymbolValidationScope, resolve_validation_scope, visible_indexed_file,
};

use regex::Regex;

use crate::{
    document::{PlanSection, PlanSectionKind, is_plan_whitespace},
    semantic_lint::{is_delete_lines_entry, is_whole_file_delete_entry, target_block_lines},
};

pub const INDEX_UNAVAILABLE: &str = "symbol_index_unavailable";
pub const INDEX_STALE: &str = "symbol_index_stale";
pub const MISSING_SYMBOL_SCOPE: &str = "target_symbol_required";
pub const UNRESOLVED_SYMBOL: &str = "target_symbol_unresolved";
pub const AMBIGUOUS_SYMBOL: &str = "target_symbol_ambiguous";
pub const INVALID_WILDCARD_REASON: &str = "target_wildcard_reason_invalid";
pub const UUID_REFERENCE: &str = "target_uuid_forbidden";
pub const SCOPE_CONFLICT: &str = "target_scope_conflict";
pub const MALFORMED_REFERENCE: &str = "target_reference_malformed";
pub const CONSUMER_COVERAGE: &str = "consumer-coverage";

/// Every code a symbol-target issue carries.
pub const SYMBOL_TARGET_ISSUE_CODES: [&str; 10] = [
    INDEX_UNAVAILABLE,
    INDEX_STALE,
    MISSING_SYMBOL_SCOPE,
    UNRESOLVED_SYMBOL,
    AMBIGUOUS_SYMBOL,
    INVALID_WILDCARD_REASON,
    UUID_REFERENCE,
    SCOPE_CONFLICT,
    MALFORMED_REFERENCE,
    CONSUMER_COVERAGE,
];

/// Python's `\s` inside a pattern: Rust's `\s` lacks the separators U+001C..U+001F.
macro_rules! py_ws {
    () => {
        r"[\s\x1c-\x1f]"
    };
}

/// Python's `_SCOPE_REASON_RE` body, compiled with IGNORECASE there and `(?i)` here.
macro_rules! scope_reason {
    () => {
        concat!(
            py_ws!(),
            "*(?:\u{2014}|\u{2013}|-)",
            py_ws!(),
            "*scope-reason",
            py_ws!(),
            "*:",
            py_ws!(),
            "*(?P<reason>.*)",
            py_ws!(),
            "*$"
        )
    };
}

/// Python's `_UUID_RE`, which `fullmatch` applies: ASCII hex only.
static UUID: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"));
/// Python's `_BACKTICK_RE`.
static BACKTICK: LazyLock<Regex> = LazyLock::new(|| regex(r"`([^`]+)`"));
/// Python's `_BULLET_RE`; Rust's `\d` is Unicode `Nd`, as Python's is.
static BULLET: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        "^",
        py_ws!(),
        "*(?:[-*+]",
        py_ws!(),
        r"+|\d+[.)]",
        py_ws!(),
        "+)"
    ))
});
/// `_SCOPE_REASON_RE.search`.
static SCOPE_REASON: LazyLock<Regex> = LazyLock::new(|| regex(concat!("(?i)", scope_reason!())));
/// `_SCOPE_REASON_RE.fullmatch`.
static SCOPE_REASON_FULL: LazyLock<Regex> =
    LazyLock::new(|| regex(concat!("(?i)^(?:", scope_reason!(), ")$")));

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid symbol target pattern")
}

/// Python's `str.strip()`.
fn strip(text: &str) -> &str {
    text.trim_matches(is_plan_whitespace)
}

/// One parsed target reference from a deliverable Targets block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolTarget {
    pub section_id: String,
    pub file_path: String,
    pub symbol: Option<String>,
    pub wildcard: bool,
    pub scope_reason: Option<String>,
    /// The token as the plan wrote it. Untrusted plan text: escape before display.
    pub raw: String,
    /// The Targets entry is a delete-lines proof, which production-size growth validates.
    pub delete_lines: bool,
    /// The Targets entry deletes the whole file, so an executed delete leaves nothing to index.
    pub delete_file: bool,
}

impl SymbolTarget {
    /// `path::*`, `path::symbol` or the bare path.
    #[must_use]
    pub fn reference(&self) -> String {
        match (&self.symbol, self.wildcard) {
            (_, true) => format!("{}::*", self.file_path),
            (Some(symbol), false) => format!("{}::{symbol}", self.file_path),
            (None, false) => self.file_path.clone(),
        }
    }
}

/// A structured, stable diagnostic for a target or index failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolValidationIssue {
    pub code: &'static str,
    /// Embeds plan text verbatim. Untrusted: escape terminal controls before display.
    pub message: String,
    pub section_id: Option<String>,
    pub file_path: Option<String>,
    /// A symbol or raw target token from the plan. Untrusted: escape before display.
    pub symbol: Option<String>,
    pub blocking: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolValidationStatus {
    Passed,
    Failed,
    Skipped,
}

/// The symbol validation envelope embedded in plan validation results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolValidationResult {
    pub status: SymbolValidationStatus,
    pub checked_targets: Vec<String>,
    pub checked_symbols: Vec<String>,
    pub issues: Vec<SymbolValidationIssue>,
}

impl SymbolValidationResult {
    /// Messages of the blocking issues, in order.
    #[must_use]
    pub fn errors(&self) -> Vec<&str> {
        self.messages(true)
    }

    /// Messages of the non-blocking issues, in order.
    #[must_use]
    pub fn warnings(&self) -> Vec<&str> {
        self.messages(false)
    }

    fn messages(&self, blocking: bool) -> Vec<&str> {
        self.issues
            .iter()
            .filter(|issue| issue.blocking == blocking)
            .map(|issue| issue.message.as_str())
            .collect()
    }
}

/// The empty envelope used when structural validation cannot proceed.
#[must_use]
pub fn skipped_symbol_validation() -> SymbolValidationResult {
    SymbolValidationResult {
        status: SymbolValidationStatus::Skipped,
        checked_targets: Vec::new(),
        checked_symbols: Vec::new(),
        issues: Vec::new(),
    }
}

/// Target references from every deliverable's Targets blocks, then a scope conflict for
/// each file that mixes exact symbols with `::*`, in first-seen file order.
#[must_use]
pub fn parse_symbol_targets(
    lines: &[&str],
    sections: &[PlanSection<'_>],
) -> (Vec<SymbolTarget>, Vec<SymbolValidationIssue>) {
    let mut targets = Vec::new();
    let mut issues = Vec::new();
    for section in sections
        .iter()
        .filter(|section| section.kind == PlanSectionKind::Deliverable)
    {
        for line in target_block_lines(lines, section) {
            let (parsed, line_issues) = parse_target_line(line, section.section_id);
            targets.extend(parsed);
            issues.extend(line_issues);
        }
    }

    // (file, has a wildcard, has an exact symbol), in first-seen order like Python's dict.
    let mut files: Vec<(&str, bool, bool)> = Vec::new();
    let mut slots: HashMap<&str, usize> = HashMap::new();
    for target in &targets {
        let slot = *slots.entry(target.file_path.as_str()).or_insert_with(|| {
            files.push((target.file_path.as_str(), false, false));
            files.len() - 1
        });
        files[slot].1 |= target.wildcard;
        files[slot].2 |= target.symbol.is_some();
    }
    issues.extend(
        files
            .into_iter()
            .filter(|(_, wildcard, exact)| *wildcard && *exact)
            .map(|(file_path, _, _)| SymbolValidationIssue {
                code: SCOPE_CONFLICT,
                message: format!(
                    "Targets for {file_path} mix exact symbols with `::*`; \
                     choose one scope form for the file"
                ),
                section_id: None,
                file_path: Some(file_path.to_owned()),
                symbol: None,
                blocking: true,
            }),
    );
    (targets, issues)
}

/// One Targets-block line as targets plus any parse issues.
#[must_use]
pub fn parse_target_line(
    line: &str,
    section_id: &str,
) -> (Vec<SymbolTarget>, Vec<SymbolValidationIssue>) {
    let (target_text, reason_suffix) = match SCOPE_REASON.find(line) {
        Some(found) => (&line[..found.start()], strip(&line[found.start()..])),
        None => (line, ""),
    };

    let matches: Vec<regex::Captures<'_>> = BACKTICK.captures_iter(target_text).collect();
    let (tokens, trailing): (Vec<&str>, &str) = if let Some(last) = matches.last() {
        let tokens = matches
            .iter()
            .map(|found| strip(found.get(1).map_or("", |token| token.as_str())))
            .collect();
        let after = last.get(0).map_or(target_text.len(), |whole| whole.end());
        let trailing = if reason_suffix.is_empty() {
            strip(&target_text[after..])
        } else {
            reason_suffix
        };
        (tokens, trailing)
    } else {
        // `_BULLET_RE.sub("", ..., count=1)` removes a prefix, since the pattern is anchored.
        let start = BULLET.find(target_text).map_or(0, |bullet| bullet.end());
        (
            strip(&target_text[start..]).split(',').map(strip).collect(),
            reason_suffix,
        )
    };

    let flags = DeleteFlags {
        delete_lines: is_delete_lines_entry(line),
        delete_file: is_whole_file_delete_entry(line),
    };
    let mut targets = Vec::new();
    let mut issues = Vec::new();
    let last = tokens.len().saturating_sub(1);
    for (index, token) in tokens.into_iter().enumerate() {
        let token_trailing = if index == last { trailing } else { "" };
        let (target, issue) = parse_target_token(token, token_trailing, section_id, flags);
        targets.extend(target);
        issues.extend(issue);
    }
    (targets, issues)
}

#[derive(Clone, Copy)]
struct DeleteFlags {
    delete_lines: bool,
    delete_file: bool,
}

/// Python's `_parse_target_token`.
fn parse_target_token(
    raw: &str,
    trailing: &str,
    section_id: &str,
    flags: DeleteFlags,
) -> (Option<SymbolTarget>, Option<SymbolValidationIssue>) {
    let mut token = raw;
    let mut reason = None;
    if let Some(found) = SCOPE_REASON.captures(raw) {
        reason = Some(strip(found.name("reason").map_or("", |text| text.as_str())));
        token = strip(&raw[..found.get(0).map_or(0, |whole| whole.start())]);
    } else if !trailing.is_empty()
        && let Some(found) = SCOPE_REASON_FULL.captures(trailing)
    {
        reason = Some(strip(found.name("reason").map_or("", |text| text.as_str())));
    }

    if UUID.is_match(token) {
        return (
            None,
            Some(target_issue(
                UUID_REFERENCE,
                "Targets must use durable qualified names instead of symbol UUIDs".to_owned(),
                section_id,
                raw,
            )),
        );
    }

    let (file_part, separator, symbol) = match token.split_once("::") {
        Some((file_part, symbol)) => (file_part, true, symbol),
        None => (token, false, ""),
    };
    let malformed = || {
        target_issue(
            MALFORMED_REFERENCE,
            format!("Malformed target reference `{raw}`"),
            section_id,
            raw,
        )
    };
    let Some(file_path) = normalize_symbol_target_path(file_part) else {
        return (None, Some(malformed()));
    };
    if separator && symbol.is_empty() {
        return (None, Some(malformed()));
    }
    if !symbol.is_empty() && UUID.is_match(symbol) {
        return (
            None,
            Some(SymbolValidationIssue {
                code: UUID_REFERENCE,
                message: format!(
                    "Target `{raw}` uses an unstable symbol UUID; use the indexed qualified_name"
                ),
                section_id: Some(section_id.to_owned()),
                file_path: Some(file_path),
                symbol: Some(symbol.to_owned()),
                blocking: true,
            }),
        );
    }
    if symbol.starts_with(':') || symbol.chars().any(is_plan_whitespace) {
        return (None, Some(malformed()));
    }

    let wildcard = symbol == "*";
    let target = SymbolTarget {
        section_id: section_id.to_owned(),
        file_path,
        symbol: (!wildcard && separator).then(|| symbol.to_owned()),
        wildcard,
        scope_reason: reason.map(str::to_owned),
        raw: raw.to_owned(),
        delete_lines: flags.delete_lines,
        delete_file: flags.delete_file,
    };
    let issue = if wildcard && reason.is_none_or(str::is_empty) {
        Some(SymbolValidationIssue {
            code: INVALID_WILDCARD_REASON,
            message: format!(
                "Wildcard target `{}` requires `scope-reason: <non-empty explanation>`",
                target.reference()
            ),
            section_id: Some(section_id.to_owned()),
            file_path: Some(target.file_path.clone()),
            symbol: None,
            blocking: true,
        })
    } else if reason.is_some() && !wildcard {
        Some(target_issue(
            MALFORMED_REFERENCE,
            format!("`scope-reason` is only valid for `::*` targets: `{raw}`"),
            section_id,
            raw,
        ))
    } else {
        None
    };
    (Some(target), issue)
}

/// Python's `_normalize_target_path`: a relative POSIX path, or `None` when malformed.
#[must_use]
pub fn normalize_symbol_target_path(value: &str) -> Option<String> {
    let mut candidate = strip(value);
    if candidate.is_empty()
        || candidate.ends_with('/')
        || candidate
            .chars()
            .any(|character| (is_plan_whitespace(character) && character != ' ') || character < ' ')
        || candidate.contains([':', '\\'])
    {
        return None;
    }
    while let Some(rest) = candidate.strip_prefix("./") {
        candidate = rest;
    }
    // `PurePosixPath`: a leading `/` (or `//`) is absolute; empty and `.` parts collapse.
    if candidate.starts_with('/') {
        return None;
    }
    let parts: Vec<&str> = candidate
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty() || parts.contains(&"..") {
        return None;
    }
    Some(parts.join("/"))
}

fn target_issue(
    code: &'static str,
    message: String,
    section_id: &str,
    raw: &str,
) -> SymbolValidationIssue {
    SymbolValidationIssue {
        code,
        message,
        section_id: Some(section_id.to_owned()),
        file_path: None,
        symbol: Some(raw.to_owned()),
        blocking: true,
    }
}
