//! The production-size growth lint: a deliverable that targets a hand-maintained production
//! file near the ceiling must name a split or move, or prove a `delete-lines` shrink. Ported
//! from Python's `_lint_production_size_growth` and its helpers (semantic_lint.py:612-936).
//!
//! Named differences from Python:
//! 1. (COORD-26935-D1) Every read is confined to the canonical project root. Python's
//!    `_is_hand_maintained_production_path`, `has_generated_header` and `_line_count`
//!    (semantic_lint.py:836-857) follow a symlink anywhere. An out-of-root growth target is
//!    skipped. An out-of-root proof target is never opened, and it gets "resolves through a
//!    symlink" when it is a file, even where Python would first read its header and call a
//!    generated one "not an existing hand-maintained production file".
//! 2. (COORD-26935-D2) Reads are capped; see `READ_CAP_BYTES` and `HEADER_CAP_BYTES`.
//! 3. (coordinator 30e06e30) A file is stat'd, opened once on its canonical path, and checked
//!    as a regular file again on the open handle before it is read. Python stats and then
//!    reads by name. The FIFO-swap race between stat and open is a named residual shared with
//!    Python (R23319-4995-71bbe58f).
//! 4. (coordinator 060973d3) A proof file that cannot be read gets the fixed text "could not
//!    be read". Python returns `str(OSError)` (semantic_lint.py:711-713), which carries the
//!    errno and the absolute path.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::document::PlanSection;

use super::inventory::{
    BACKTICK, BULLET, PRIMARY_TOKEN_SEPARATOR, primary_target_path, py_strip, suffix,
};
use super::production_size::{
    FileRead, decode_ignoring_errors, group_digits, has_generated_header, py_suffix, read_capped,
};
use super::{
    PRODUCTION_SIZE_CEILING, PRODUCTION_SIZE_GROWTH_THRESHOLD, SemanticLintDetails,
    SemanticLintIssue, collect_strict_target_inventory, find_file_paths_in_text,
    is_production_source_path, normalize_file_path, parse_delete_lines_proof,
    production_line_count, project_delete_lines, section_body_lines, target_block_lines,
};

const CODE: &str = "production-size-growth";

/// Python's `_SPLIT_MOVE_RE`.
static SPLIT_MOVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:split|move)\b").expect("valid split/move pattern"));

/// Whether a Targets entry is a `delete-lines` proof candidate, which must parse.
#[must_use]
pub fn is_delete_lines_entry(line: &str) -> bool {
    let mut parts = line.split(PRIMARY_TOKEN_SEPARATOR);
    let first = BULLET.replacen(parts.next().unwrap_or_default(), 1, "");
    let metadata: Vec<&str> = parts.map(py_strip).collect();
    std::iter::once(py_strip(&first))
        .chain(metadata.iter().copied())
        .any(|item| item.starts_with("operation: delete-lines"))
        || metadata
            .iter()
            .take_while(|item| !item.starts_with("scope-reason:"))
            .any(|item| item.contains("delete-lines"))
}

/// Whether a Targets entry deletes its file's entire `::*` scope.
#[must_use]
pub fn is_whole_file_delete_entry(line: &str) -> bool {
    let mut parts = line.split(PRIMARY_TOKEN_SEPARATOR);
    let primary = BULLET.replacen(parts.next().unwrap_or_default(), 1, "");
    let target = py_strip(&primary).trim_matches('`');
    let operations: Vec<&str> = parts
        .map(py_strip)
        .filter(|item| item.starts_with("operation:"))
        .collect();
    target.ends_with("::*") && operations == ["operation: delete"]
}

/// One deliverable section's `production-size-growth` issues against the files under
/// `project_root`.
#[must_use]
pub fn lint_production_size_growth(
    lines: &[&str],
    section: &PlanSection<'_>,
    project_root: &Path,
) -> Vec<SemanticLintIssue> {
    let entries = target_block_lines(lines, section);
    let root = std::fs::canonicalize(project_root).ok();
    let mut issues = Vec::new();
    let mut proof_paths: BTreeSet<Option<String>> = BTreeSet::new();
    for line in entries.iter().filter(|line| is_delete_lines_entry(line)) {
        let (file_path, error) =
            delete_lines_proof_error(line, &entries, project_root, root.as_deref());
        proof_paths.insert(file_path.clone());
        if let Some(proof_error) = error {
            let target = file_path
                .as_deref()
                .unwrap_or("an unrecoverable target path");
            issues.push(issue(
                section,
                format!("delete-lines proof for {target} does not hold: {proof_error}"),
                SemanticLintDetails::DeleteLinesProofFailed {
                    file_path,
                    proof_error,
                },
            ));
        }
    }
    for file_path in collect_strict_target_inventory(lines, section) {
        if proof_paths.contains(&Some(file_path.clone())) {
            continue;
        }
        let Some(line_count) = growth_line_count(project_root, root.as_deref(), &file_path) else {
            continue;
        };
        if line_count < PRODUCTION_SIZE_GROWTH_THRESHOLD {
            continue;
        }
        let status = split_status(lines, section, &entries, project_root, &file_path);
        if is_whole_file_deletion(&entries, &file_path) || status == "matched" {
            continue;
        }
        let candidates = split_candidates(&entries, project_root, &file_path);
        let named = if candidates.is_empty() {
            "none".to_owned()
        } else {
            candidates.into_iter().collect::<Vec<_>>().join(", ")
        };
        issues.push(issue(
            section,
            format!(
                "target {file_path} has {} lines and is already near the {}-line production \
                 ceiling; target a new same-extension file and name the split or move in this \
                 deliverable. {status} split path. Candidate split targets: {named}; use an \
                 unambiguous qualified path",
                group_digits(&line_count.to_string()),
                group_digits(&PRODUCTION_SIZE_CEILING.to_string()),
            ),
            SemanticLintDetails::ProductionSizeGrowth {
                file_path,
                line_count,
                threshold: PRODUCTION_SIZE_GROWTH_THRESHOLD,
                ceiling: PRODUCTION_SIZE_CEILING,
            },
        ));
    }
    issues
}

fn issue(
    section: &PlanSection<'_>,
    message: String,
    details: SemanticLintDetails,
) -> SemanticLintIssue {
    SemanticLintIssue {
        code: CODE,
        section_id: section.section_id.to_owned(),
        message,
        line: Some(section.source_span.0),
        details,
    }
}

/// The production line count of a hand-maintained production target inside the root, or
/// `None` when the target is not one (Python's `_is_hand_maintained_production_path`, plus
/// root confinement) or cannot be read (Python counts that as 0, below the threshold).
fn growth_line_count(project_root: &Path, root: Option<&Path>, file_path: &str) -> Option<usize> {
    if !is_production_source_path(file_path) {
        return None;
    }
    let canonical = std::fs::canonicalize(project_root.join(file_path)).ok()?;
    if !canonical.starts_with(root?) {
        return None;
    }
    let FileRead::Bytes { data, .. } = read_capped(&canonical) else {
        return None;
    };
    if has_generated_header(&data) {
        return None;
    }
    Some(production_line_count(
        &decode_ignoring_errors(&data),
        py_suffix(file_path),
    ))
}

/// Python's `_delete_lines_proof_error`: the candidate's path and why its proof fails.
fn delete_lines_proof_error(
    line: &str,
    entries: &[&str],
    project_root: &Path,
    root: Option<&Path>,
) -> (Option<String>, Option<String>) {
    let proof = match parse_delete_lines_proof(line) {
        Ok(proof) => proof,
        Err(error) => return (primary_target_path(line), Some(error.to_string())),
    };
    let path = proof.path.clone();
    let fail = |message: String| (Some(path.clone()), Some(message));
    let owners = entries
        .iter()
        .filter(|entry| primary_target_path(entry).as_deref() == Some(path.as_str()))
        .count();
    if owners > 1 {
        return fail(format!(
            "{path} has another Targets entry beside its delete-lines proof"
        ));
    }
    let not_existing = format!("{path} is not an existing hand-maintained production file");
    let through_symlink = format!("{path} resolves through a symlink");
    if !is_production_source_path(&path) {
        return fail(not_existing);
    }
    let (Some(root), Ok(canonical)) = (root, std::fs::canonicalize(project_root.join(&path)))
    else {
        return fail(not_existing);
    };
    if !canonical.starts_with(root) {
        // Never opened: only its file type decides between Python's two messages.
        let is_file = std::fs::metadata(&canonical).is_ok_and(|metadata| metadata.is_file());
        return fail(if is_file {
            through_symlink
        } else {
            not_existing
        });
    }
    let (data, over_cap) = match read_capped(&canonical) {
        FileRead::NotFile => return fail(not_existing),
        FileRead::Failed => (None, false),
        FileRead::Bytes { data, over_cap } => (Some(data), over_cap),
    };
    if data.as_deref().is_some_and(has_generated_header) {
        return fail(not_existing);
    }
    if canonical != root.join(&path) {
        return fail(through_symlink);
    }
    let Some(data) = data else {
        return fail(format!("{path} could not be read"));
    };
    if over_cap {
        return fail(format!("{path} exceeds the 16 MiB read cap"));
    }
    match project_delete_lines(&proof, &data) {
        Ok(_) => (Some(path), None),
        Err(error) => fail(error.to_string()),
    }
}

/// Python's `_is_whole_file_deletion`: every entry for the file deletes its whole scope.
fn is_whole_file_deletion(entries: &[&str], file_path: &str) -> bool {
    let mut owned = entries
        .iter()
        .filter(|entry| primary_target_path(entry).as_deref() == Some(file_path))
        .peekable();
    owned.peek().is_some() && owned.all(|entry| is_whole_file_delete_entry(entry))
}

/// Python's `_bare_target_paths`: every non-symbol path the Targets entries name.
fn bare_target_paths(entries: &[&str]) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    for line in entries {
        let ticked: Vec<String> = BACKTICK
            .captures_iter(line)
            .filter_map(|captures| captures.get(1))
            .map(|matched| py_strip(matched.as_str()).to_owned())
            .collect();
        let candidates = if ticked.is_empty() {
            BULLET
                .replacen(line, 1, "")
                .split(',')
                .map(|token| py_strip(token).to_owned())
                .filter(|token| !token.is_empty())
                .collect()
        } else {
            ticked
        };
        paths.extend(
            candidates
                .iter()
                .filter(|candidate| !candidate.contains("::"))
                .filter_map(|candidate| normalize_file_path(candidate)),
        );
    }
    paths
}

/// Python's `_new_split_target_candidates`: same-extension bare targets that do not exist yet.
/// `exists()` is metadata only and is never followed by a read.
fn split_candidates(entries: &[&str], project_root: &Path, large_file: &str) -> BTreeSet<String> {
    let extension = suffix(large_file);
    bare_target_paths(entries)
        .into_iter()
        .filter(|target| suffix(target) == extension && !project_root.join(target).exists())
        .collect()
}

/// Python's `_matching_target_suffixes`.
fn matching_targets<'a>(mention: &str, targets: &'a BTreeSet<String>) -> BTreeSet<&'a str> {
    targets
        .iter()
        .filter(|target| *target == mention || target.ends_with(&format!("/{mention}")))
        .map(String::as_str)
        .collect()
}

/// Python's `_body_paragraphs`: stripped non-blank lines joined by one space per paragraph.
fn body_paragraphs(lines: &[&str]) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();
    for line in lines {
        let stripped = py_strip(line);
        if stripped.is_empty() {
            if !paragraph.is_empty() {
                paragraphs.push(paragraph.join(" "));
                paragraph.clear();
            }
        } else {
            paragraph.push(stripped);
        }
    }
    if !paragraph.is_empty() {
        paragraphs.push(paragraph.join(" "));
    }
    paragraphs
}

/// Python's `_new_split_target_status`: `matched`, `ambiguous`, `unmatched` or `missing`.
fn split_status(
    lines: &[&str],
    section: &PlanSection<'_>,
    entries: &[&str],
    project_root: &Path,
    large_file: &str,
) -> &'static str {
    let mut targets = bare_target_paths(entries);
    targets.insert(large_file.to_owned());
    let candidates = split_candidates(entries, project_root, large_file);
    if candidates.is_empty() {
        return "missing";
    }
    let mut status = "missing";
    for paragraph in body_paragraphs(&section_body_lines(lines, section, true, true)) {
        if !SPLIT_MOVE.is_match(&paragraph) {
            continue;
        }
        let mentioned = find_file_paths_in_text(&paragraph);
        let names_large_file = mentioned.iter().any(|mention| {
            let matches = matching_targets(mention, &targets);
            matches.len() == 1 && matches.contains(large_file)
        });
        if !names_large_file {
            continue;
        }
        for mention in &mentioned {
            let matches = matching_targets(mention, &targets);
            if matches.iter().any(|target| candidates.contains(*target)) {
                if matches.len() == 1 {
                    return "matched";
                }
                status = "ambiguous";
            } else if matches.is_empty() && mention != large_file && status != "ambiguous" {
                status = "unmatched";
            }
        }
    }
    status
}
