//! Python's per-file symbol-target checks (`_validate_file_targets`,
//! `_validate_unindexed_targets`, `_file_sha256`): one file's targets against its visible
//! code-index record and the bytes on disk.
//!
//! Named difference D1: a target file is read only when its canonical path stays inside the
//! canonical root. A path that escapes the root, through any component, or a dangling symlink
//! counts as present but unreadable: it is no deletion, it is no existing file for an unindexed
//! target, and an indexed record of it is stale. Python follows the path. Under a root that
//! cannot be canonicalized, nothing is read and nothing counts as deleted.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use super::{
    AMBIGUOUS_SYMBOL, INDEX_STALE, INDEX_UNAVAILABLE, INVALID_WILDCARD_REASON,
    MISSING_SYMBOL_SCOPE, SymbolTarget, SymbolValidationIssue, UNRESOLVED_SYMBOL,
    scope::{SymbolIndexStorage, SymbolValidationScope, visible_indexed_file},
    strip,
};

/// Python's `_validate_file_targets`: the issues for one file's targets, in target order.
pub fn validate_file_targets<S: SymbolIndexStorage + ?Sized>(
    storage: &S,
    scope: &SymbolValidationScope,
    file_path: &str,
    targets: &[SymbolTarget],
    completed_section_ids: &HashSet<String>,
) -> Vec<SymbolValidationIssue> {
    let entry = scope.filesystem_root.join(file_path);
    if targets.iter().all(|target| target.delete_file) && is_deleted(&scope.filesystem_root, &entry)
    {
        // An executed whole-file delete leaves no bytes for any index record to describe.
        return Vec::new();
    }
    let regular_file = contained_path(&scope.filesystem_root, &entry).filter(|path| path.is_file());
    let (selected_project_id, indexed_file) = match visible_indexed_file(storage, scope, file_path)
    {
        Ok(visible) => visible,
        Err(error) => {
            return vec![file_issue(
                INDEX_UNAVAILABLE,
                format!("Could not read code index record for {file_path}: {error}"),
                file_path,
            )];
        }
    };
    let Some(indexed_file) = indexed_file else {
        return validate_unindexed_targets(targets, completed_section_ids, regular_file.is_some());
    };

    let current_hash = regular_file.as_deref().and_then(file_sha256);
    if current_hash.as_deref() != Some(indexed_file.content_hash.as_str()) {
        return vec![file_issue(
            INDEX_STALE,
            format!(
                "Code index is stale for {file_path}; refresh it before validating symbol targets"
            ),
            file_path,
        )];
    }

    let symbols = match storage.get_symbols_for_file(
        &selected_project_id,
        file_path,
        &indexed_file.content_hash,
    ) {
        Ok(symbols) => symbols,
        Err(error) => {
            return vec![file_issue(
                INDEX_UNAVAILABLE,
                format!("Could not read indexed symbols for {file_path}: {error}"),
                file_path,
            )];
        }
    };
    if indexed_file.symbol_count > 0 && symbols.is_empty() {
        return vec![file_issue(
            INDEX_UNAVAILABLE,
            format!("Code index record for {file_path} reports symbols but none are available"),
            file_path,
        )];
    }

    let mut qualified_names: HashMap<&str, usize> = HashMap::new();
    for symbol in &symbols {
        *qualified_names
            .entry(symbol.qualified_name.as_str())
            .or_default() += 1;
    }
    let mut issues = Vec::new();
    for target in targets {
        if target.wildcard {
            continue;
        }
        let Some(symbol) = &target.symbol else {
            if !symbols.is_empty() && !completed_section_ids.contains(&target.section_id) {
                issues.push(target_issue(
                    MISSING_SYMBOL_SCOPE,
                    format!(
                        "Target `{}` contains indexed symbols; name exact qualified symbols or \
                         use a justified `::*` scope",
                        target.file_path
                    ),
                    target,
                ));
            }
            continue;
        };
        match qualified_names.get(symbol.as_str()).copied().unwrap_or(0) {
            0 => issues.push(target_issue(
                UNRESOLVED_SYMBOL,
                format!(
                    "Target `{}` does not match an indexed qualified_name in that file",
                    target.reference()
                ),
                target,
            )),
            1 => {}
            count => issues.push(target_issue(
                AMBIGUOUS_SYMBOL,
                format!(
                    "Target `{}` matches {count} indexed symbols in that file",
                    target.reference()
                ),
                target,
            )),
        }
    }
    issues
}

/// Python's `_validate_unindexed_targets`: targets of a file with no visible index record.
fn validate_unindexed_targets(
    targets: &[SymbolTarget],
    completed_section_ids: &HashSet<String>,
    existing_file: bool,
) -> Vec<SymbolValidationIssue> {
    let mut issues = Vec::new();
    for target in targets {
        if completed_section_ids.contains(&target.section_id) {
            continue;
        }
        if target.wildcard && strip(target.scope_reason.as_deref().unwrap_or("")).is_empty() {
            issues.push(target_issue(
                INVALID_WILDCARD_REASON,
                format!(
                    "Wildcard target `{}` requires `scope-reason: <non-empty explanation>`",
                    target.reference()
                ),
                target,
            ));
            continue;
        }
        // A delete-lines proof must use `::*`; production-size growth checks it against the
        // bytes. A justified whole-file scope describes existing bytes without naming symbols.
        if target.symbol.is_some() || (target.wildcard && !target.delete_lines && !existing_file) {
            issues.push(target_issue(
                UNRESOLVED_SYMBOL,
                format!(
                    "Target `{}` names symbol scope for a file with no index record",
                    target.reference()
                ),
                target,
            ));
        }
    }
    issues
}

/// D1: the canonical path of `entry` when it stays inside the canonical `root`.
fn contained_path(root: &Path, entry: &Path) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let canonical = entry.canonicalize().ok()?;
    canonical.starts_with(&root).then_some(canonical)
}

/// D1: `entry` is absent and its nearest existing ancestor is inside the canonical `root`.
fn is_deleted(root: &Path, entry: &Path) -> bool {
    std::fs::symlink_metadata(entry).is_err()
        && entry
            .ancestors()
            .skip(1)
            .find(|ancestor| std::fs::symlink_metadata(ancestor).is_ok())
            .is_some_and(|ancestor| contained_path(root, ancestor).is_some())
}

/// Python's `_file_sha256`: the lowercase hex SHA-256 of the file, read in 1 MiB chunks, or
/// `None` when it cannot be opened or read.
fn file_sha256(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(
        hasher
            .finalize()
            .iter()
            .fold(String::with_capacity(64), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            }),
    )
}

fn file_issue(code: &'static str, message: String, file_path: &str) -> SymbolValidationIssue {
    SymbolValidationIssue {
        code,
        message,
        section_id: None,
        file_path: Some(file_path.to_owned()),
        symbol: None,
        blocking: true,
    }
}

fn target_issue(
    code: &'static str,
    message: String,
    target: &SymbolTarget,
) -> SymbolValidationIssue {
    SymbolValidationIssue {
        code,
        message,
        section_id: Some(target.section_id.clone()),
        file_path: Some(target.file_path.clone()),
        symbol: target.symbol.clone(),
        blocking: true,
    }
}
