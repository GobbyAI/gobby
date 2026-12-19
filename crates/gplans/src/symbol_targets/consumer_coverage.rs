//! Python's consumer-coverage stage (`_validate_consumer_coverage` and its helpers,
//! symbol_targets.py:615-734): files that use an exactly targeted symbol must be targeted too,
//! or listed in the section's `Consumers unchanged` inventory.
//!
//! Consumer paths come from index rows and are untrusted. A consumer file is opened only when
//! its canonical path stays inside the canonical root and names a regular file.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Component, Path, PathBuf},
};

use gobby_core::deployment::resolve_user_path;

use super::{
    CONSUMER_COVERAGE, INDEX_STALE, INDEX_UNAVAILABLE, SymbolTarget, SymbolValidationIssue,
    scope::{IndexReadError, SymbolIndexStorage, SymbolValidationScope},
};
use crate::semantic_lint::is_hand_written_file;

/// Consumer files by project id and symbol id.
type UsageCache = HashMap<(String, String), Vec<String>>;

/// Python's `_validate_consumer_coverage`: one issue per exact target whose symbol has consumers
/// that are neither targeted nor in that section's `unchanged` inventory. A failed index read
/// answers the single non-blocking "skipped" issue instead.
pub fn validate_consumer_coverage<S: SymbolIndexStorage + ?Sized>(
    storage: &S,
    scope: &SymbolValidationScope,
    targets: &[SymbolTarget],
    unchanged: &BTreeMap<String, BTreeSet<String>>,
    blocking: bool,
) -> Vec<SymbolValidationIssue> {
    let root = scope.filesystem_root.canonicalize().ok();
    let targeted: HashSet<&str> = targets.iter().map(|t| t.file_path.as_str()).collect();
    let mut usage_cache = UsageCache::new();
    let mut issues = Vec::new();
    for target in targets {
        let Some(symbol) = target.symbol.as_deref() else {
            continue;
        };
        let Ok(mut missing) = symbol_consumers(storage, scope, target, symbol, &mut usage_cache)
        else {
            return vec![consumer_coverage_skipped(
                "code index usages are unavailable",
            )];
        };
        let section_unchanged = unchanged.get(&target.section_id);
        missing.retain(|consumer| {
            !targeted.contains(consumer.as_str())
                && !section_unchanged.is_some_and(|paths| paths.contains(consumer))
                && root
                    .as_deref()
                    .is_some_and(|root| is_owned_consumer(root, consumer))
        });
        if missing.is_empty() {
            continue;
        }
        let missing: Vec<String> = missing.into_iter().collect();
        issues.push(SymbolValidationIssue {
            code: CONSUMER_COVERAGE,
            message: format!(
                "consumer-coverage: section {}: symbol `{}` has consumers missing from Targets or \
                 its Consumers unchanged inventory: {}",
                target.section_id,
                target.reference(),
                missing.join(", ")
            ),
            section_id: Some(target.section_id.clone()),
            file_path: Some(target.file_path.clone()),
            symbol: target.symbol.clone(),
            blocking,
        });
    }
    issues
}

/// Python's `_symbol_consumers`: the symbol's consumers across every index the scope sees. A
/// worktree overlay records only consumers edited there, so the parent index is read too. An
/// index counts only when exactly one symbol with an id matches.
fn symbol_consumers<S: SymbolIndexStorage + ?Sized>(
    storage: &S,
    scope: &SymbolValidationScope,
    target: &SymbolTarget,
    symbol: &str,
    usage_cache: &mut UsageCache,
) -> Result<BTreeSet<String>, IndexReadError> {
    let mut consumers = BTreeSet::new();
    for project_id in scope.project_ids() {
        let Some(file) = storage.get_file(project_id, &target.file_path)? else {
            continue;
        };
        let symbols =
            storage.get_symbols_for_file(project_id, &target.file_path, &file.content_hash)?;
        let mut matches = symbols
            .into_iter()
            .filter(|row| row.qualified_name == symbol)
            .filter_map(|row| row.id.filter(|id| !id.is_empty()));
        let (Some(symbol_id), None) = (matches.next(), matches.next()) else {
            continue;
        };
        let usage_key = (project_id.to_owned(), symbol_id);
        if let Some(cached) = usage_cache.get(&usage_key) {
            consumers.extend(cached.iter().cloned());
            continue;
        }
        let usages = storage.get_symbol_usages(project_id, &usage_key.1)?;
        consumers.extend(usages.iter().cloned());
        usage_cache.insert(usage_key, usages);
    }
    Ok(consumers)
}

/// Python's `_consumer_coverage_skip_reason`: why the index cannot judge coverage for this
/// checkout, given the root it was built from and the issues found so far. The reason can embed
/// both roots; escape it before display.
pub fn consumer_coverage_skip_reason(
    indexed_root: Option<&str>,
    project_root: &Path,
    issues: &[SymbolValidationIssue],
) -> Option<String> {
    if issues
        .iter()
        .any(|issue| issue.code == INDEX_UNAVAILABLE || issue.code == INDEX_STALE)
    {
        return Some("code index does not cover the plan checkout".to_owned());
    }
    let indexed_root = indexed_root.filter(|root| !root.is_empty())?;
    if resolve(Path::new(indexed_root)) == resolve(project_root) {
        return None;
    }
    if project_root.join(".git").is_file() {
        return Some("code index does not cover this worktree checkout (#20664)".to_owned());
    }
    Some(format!(
        "code index covers {indexed_root}, not plan checkout {}",
        project_root.display()
    ))
}

/// Python's non-strict `Path.resolve()`. The leading `.` keeps `resolve_user_path` from
/// expanding `~`, which `resolve()` leaves literal; an absolute path replaces it.
fn resolve(path: &Path) -> PathBuf {
    resolve_user_path(&Path::new(".").join(path))
}

/// Python's `_consumer_coverage_skipped`.
pub fn consumer_coverage_skipped(reason: &str) -> SymbolValidationIssue {
    SymbolValidationIssue {
        code: CONSUMER_COVERAGE,
        message: format!("consumer-coverage skipped: {reason}"),
        section_id: None,
        file_path: None,
        symbol: None,
        blocking: false,
    }
}

/// Python's `_is_owned_consumer`: a hand-written file of this checkout, outside `node_modules`
/// and `vendor`. `root` is canonical.
fn is_owned_consumer(root: &Path, file_path: &str) -> bool {
    // Rebuilt from its parts, as `PurePosixPath` normalizes `./` and a trailing slash.
    let mut entry = root.to_path_buf();
    let mut named = false;
    for part in Path::new(file_path).components() {
        match part {
            Component::CurDir => {}
            Component::Normal(name) if name != "node_modules" && name != "vendor" => {
                entry.push(name);
                named = true;
            }
            _ => return false,
        }
    }
    named
        && entry
            .canonicalize()
            .is_ok_and(|path| path.starts_with(root) && is_hand_written_file(&path))
}
