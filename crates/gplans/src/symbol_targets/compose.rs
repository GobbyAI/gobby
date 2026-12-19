//! Python's `validate_symbol_targets` (symbol_targets.py:185-310, with its helpers at
//! :748-806): runs the parsing, scope, per-file and consumer-coverage stages in order and
//! settles the overall status. It opens no file itself and logs nothing.

use std::collections::{HashMap, HashSet};

use super::{
    INDEX_STALE, INDEX_UNAVAILABLE, SymbolTarget, SymbolValidationIssue, SymbolValidationResult,
    SymbolValidationStatus, consumer_coverage_skip_reason, consumer_coverage_skipped,
    parse_symbol_targets, resolve_validation_scope,
    scope::{ProjectContext, SymbolIndexStorage},
    validate_consumer_coverage, validate_file_targets,
};
use crate::{document::PlanSection, semantic_lint::collect_unchanged_consumers};

/// How one validation run treats what it finds.
#[derive(Debug, Clone, Copy)]
pub struct SymbolValidationOptions<'a> {
    /// The logical project the caller asked for; a context of another project is refused.
    pub expected_project_id: Option<&'a str>,
    /// Whether an index that is missing, unreadable or stale fails the plan.
    pub required: bool,
    pub consumer_coverage_blocking: bool,
    /// Completed and executed section ids together, unlike semantic lint, which takes the
    /// executed ids only.
    pub completed_section_ids: &'a HashSet<String>,
}

/// Validates the plan's targets against the project's code index. `None` for `code_index`
/// means the caller has no index to offer.
#[must_use]
pub fn validate_symbol_targets<S: SymbolIndexStorage + ?Sized>(
    lines: &[&str],
    sections: &[PlanSection<'_>],
    context: Option<&ProjectContext>,
    code_index: Option<&S>,
    options: &SymbolValidationOptions<'_>,
) -> SymbolValidationResult {
    let required = options.required;
    let (targets, mut issues) = parse_symbol_targets(lines, sections);
    let has_exact_targets = targets.iter().any(|target| target.symbol.is_some());
    let unavailable = |message| index_unavailable(required, message, has_exact_targets);

    let scope = resolve_validation_scope(context, options.expected_project_id);
    let (scope, storage) = match (scope, code_index) {
        (Ok(scope), Some(storage)) => (scope, storage),
        (scope, code_index) => {
            let mut missing = Vec::new();
            if let Err(error) = scope {
                missing.push(error);
            }
            if code_index.is_none() {
                missing.push("code index".to_owned());
            }
            let prefix = if required {
                "Symbol validation cannot run"
            } else {
                "Symbol validation skipped"
            };
            return unavailable(format!("{prefix}: unavailable {}", missing.join(", ")));
        }
    };

    let mut indexed_root = None;
    for project_id in scope.project_ids() {
        let stats = match storage.get_project_stats(project_id) {
            Ok(Some(stats)) => stats,
            Ok(None) => {
                return unavailable(format!(
                    "No code index is available for project {project_id}"
                ));
            }
            Err(error) => return unavailable(format!("Code index is unavailable: {error}")),
        };
        if project_id == scope.primary_project_id {
            indexed_root = stats.root_path;
        }
    }

    let (unchanged, unchanged_issues) =
        collect_unchanged_consumers(lines, sections, Some(&scope.filesystem_root));
    issues.extend(
        unchanged_issues
            .into_iter()
            .map(|issue| SymbolValidationIssue {
                code: issue.code,
                message: issue.to_error(),
                section_id: Some(issue.section_id),
                file_path: None,
                symbol: None,
                blocking: true,
            }),
    );
    for file_targets in targets_by_file(&targets) {
        issues.extend(validate_file_targets(
            storage,
            &scope,
            &file_targets[0].file_path,
            &file_targets,
            options.completed_section_ids,
        ));
    }

    if has_exact_targets {
        match consumer_coverage_skip_reason(
            indexed_root.as_deref(),
            &scope.filesystem_root,
            &issues,
        ) {
            Some(reason) => issues.push(consumer_coverage_skipped(&reason)),
            None => issues.extend(validate_consumer_coverage(
                storage,
                &scope,
                &targets,
                &unchanged,
                options.consumer_coverage_blocking,
            )),
        }
    }

    let index_gap = issues
        .iter()
        .any(|issue| issue.code == INDEX_UNAVAILABLE || issue.code == INDEX_STALE);
    let status = if !required && index_gap {
        for issue in &mut issues {
            issue.blocking = false;
        }
        SymbolValidationStatus::Skipped
    } else if issues.iter().any(|issue| issue.blocking) {
        SymbolValidationStatus::Failed
    } else {
        SymbolValidationStatus::Passed
    };
    SymbolValidationResult {
        status,
        checked_targets: unique_references(targets.iter()),
        checked_symbols: unique_references(targets.iter().filter(|t| t.symbol.is_some())),
        issues,
    }
}

/// The result when the index cannot be read at all. It drops every other finding, as Python
/// does. `message` can carry an index error's text, which is untrusted.
fn index_unavailable(
    required: bool,
    message: String,
    has_exact_targets: bool,
) -> SymbolValidationResult {
    let mut issues = vec![SymbolValidationIssue {
        code: INDEX_UNAVAILABLE,
        message,
        section_id: None,
        file_path: None,
        symbol: None,
        blocking: required,
    }];
    if has_exact_targets {
        issues.push(consumer_coverage_skipped(
            "project code index is unavailable",
        ));
    }
    SymbolValidationResult {
        status: if required {
            SymbolValidationStatus::Failed
        } else {
            SymbolValidationStatus::Skipped
        },
        checked_targets: Vec::new(),
        checked_symbols: Vec::new(),
        issues,
    }
}

/// The targets of each file, with files in first-seen order. No group is empty.
fn targets_by_file(targets: &[SymbolTarget]) -> Vec<Vec<SymbolTarget>> {
    let mut groups: Vec<Vec<SymbolTarget>> = Vec::new();
    let mut slots: HashMap<&str, usize> = HashMap::new();
    for target in targets {
        let slot = *slots.entry(&target.file_path).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[slot].push(target.clone());
    }
    groups
}

/// Each reference once, in first-seen order.
fn unique_references<'a>(targets: impl Iterator<Item = &'a SymbolTarget>) -> Vec<String> {
    let mut seen = HashSet::new();
    targets
        .map(SymbolTarget::reference)
        .filter(|reference| seen.insert(reference.clone()))
        .collect()
}
