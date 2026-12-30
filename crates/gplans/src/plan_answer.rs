//! The JSON answer of plan validation, as Python's `validate_plan_file` builds it.
//!
//! Differences from Python: every string has its non-printable characters escaped, and the texts
//! for an unreadable plan file and for a failed completion lookup are fixed, so no message of the
//! operating system or the database reaches the answer. A plan path outside the checkout, missing
//! or not, and one through a symlink each get a fixed text with no path. Nothing here logs.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::{
    completed_sections::CompletedSectionsError,
    plan_validation::PlanValidation,
    semantic_lint::{
        SemanticLintDetails, SemanticLintIssue, SemanticLintResult, escape_unprintable,
    },
    structure_errors::{python_path, structural_errors},
    symbol_targets::{
        SymbolValidationIssue, SymbolValidationResult, SymbolValidationStatus,
        skipped_symbol_validation,
    },
    validation::{PlanStructure, PlanStructureError},
};

/// How far the validation of one plan file came.
#[derive(Debug)]
pub enum PlanFileOutcome<'a> {
    NotFound,
    /// The plan file exists, but reading it failed.
    Unreadable,
    TooLarge,
    /// The plan path leads outside the project checkout, whether or not a file is there.
    OutsideCheckout,
    /// The plan path passes through a symlink under the checkout root.
    SymlinkedPath,
    MissingExpansionManifest,
    Structural(&'a [PlanStructureError<'a>]),
    ExemptionsUnavailable(&'a CompletedSectionsError),
    Validated(&'a PlanStructure<'a>, &'a PlanValidation),
}

/// The answer for one plan file.
///
/// The strings hold untrusted plan text with hidden characters escaped. They are for display: an
/// escaped ID, path or symbol may differ from the stored one, so look things up with the typed
/// results instead.
#[must_use]
pub fn plan_answer(plan_path: &Path, outcome: &PlanFileOutcome<'_>) -> Value {
    let mut answer = raw_answer(plan_path, outcome);
    // Last, so that it covers every field.
    escape_strings(&mut answer);
    answer
}

/// Object keys are fixed names or phase digits, never plan text.
fn escape_strings(value: &mut Value) {
    match value {
        Value::String(text) => *text = escape_unprintable(text).into_owned(),
        Value::Array(items) => items.iter_mut().for_each(escape_strings),
        Value::Object(fields) => fields.values_mut().for_each(escape_strings),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn raw_answer(plan_path: &Path, outcome: &PlanFileOutcome<'_>) -> Value {
    let skipped = || symbols_value(&skipped_symbol_validation());
    let failure = |errors: Vec<String>, warnings: Vec<String>| {
        json!({
            "valid": false,
            "errors": errors,
            "warnings": warnings,
            "symbol_validation": skipped(),
        })
    };
    match outcome {
        PlanFileOutcome::NotFound => failure(
            vec![format!("Plan file not found: {}", python_path(plan_path))],
            Vec::new(),
        ),
        PlanFileOutcome::Unreadable => failure(
            vec!["Plan file is not contract-conforming: the plan file cannot be read".to_owned()],
            Vec::new(),
        ),
        PlanFileOutcome::TooLarge => failure(
            vec!["Plan file exceeds the configured byte limit".to_owned()],
            Vec::new(),
        ),
        PlanFileOutcome::OutsideCheckout => failure(
            vec!["Plan file is outside the project checkout".to_owned()],
            Vec::new(),
        ),
        PlanFileOutcome::SymlinkedPath => failure(
            vec!["Plan file path contains a symlink".to_owned()],
            Vec::new(),
        ),
        PlanFileOutcome::MissingExpansionManifest => failure(
            vec!["missing manifest (expansion requires a Task Manifest section)".to_owned()],
            Vec::new(),
        ),
        PlanFileOutcome::Structural(errors) => {
            let texts = structural_errors(plan_path, errors);
            // Python's parser reports a missing plan ID as a warning, which then fails the plan.
            let warnings = match errors {
                [PlanStructureError::MissingPlanId { .. }] => texts.clone(),
                _ => Vec::new(),
            };
            failure(texts, warnings)
        }
        PlanFileOutcome::ExemptionsUnavailable(error) => {
            let reason = error.reason();
            json!({
                "valid": false,
                "condition": "completed_section_exemptions_unavailable",
                "errors": [format!("completed-section exemptions unavailable: {reason}")],
                "warnings": [],
                "symbol_validation": skipped(),
            })
        }
        PlanFileOutcome::Validated(_, validation) if !validation.valid() => json!({
            "valid": false,
            "errors": validation.errors(),
            "warnings": validation.warnings(),
            "semantic_lint": lint_value(&validation.semantic_lint),
            "symbol_validation": symbols_value(&validation.symbol_validation),
        }),
        PlanFileOutcome::Validated(structure, validation) => {
            let phases: Map<String, Value> = structure
                .phases()
                .iter()
                .map(|(number, title)| ((*number).to_owned(), json!(title)))
                .collect();
            json!({
                "valid": true,
                "path": python_path(plan_path),
                "phase_count": phases.len(),
                "phases": phases,
                "deliverable_count": structure.deliverable_count,
                "contract_plan": true,
                "warnings": validation.warnings(),
                "symbol_validation": symbols_value(&validation.symbol_validation),
            })
        }
    }
}

fn lint_value(result: &SemanticLintResult) -> Value {
    let issues: Vec<_> = result.issues.iter().map(lint_issue_value).collect();
    let mut value = json!({"valid": result.valid(), "issues": issues});
    if !result.warnings.is_empty() {
        value["warnings"] = json!(result.warnings);
    }
    value
}

fn lint_issue_value(issue: &SemanticLintIssue) -> Value {
    let mut value = json!({
        "code": issue.code,
        "section_id": issue.section_id,
        "message": issue.message,
    });
    if let Some(line) = issue.line {
        value["line"] = json!(line);
    }
    let details = match &issue.details {
        SemanticLintDetails::TargetCoverage {
            missing_paths,
            targets,
        } => json!({"missing_paths": missing_paths, "targets": targets}),
        SemanticLintDetails::TableRowDecomposition {
            table_data_rows,
            acceptance_items,
            missing_rows,
        } => json!({
            "table_data_rows": table_data_rows,
            "acceptance_items": acceptance_items,
            "missing_rows": missing_rows,
        }),
        SemanticLintDetails::UnresolvedDependency { reference } => json!({"reference": reference}),
        SemanticLintDetails::SharedTargetOrdering {
            file_path,
            sections,
        } => json!({"file_path": file_path, "sections": sections}),
        SemanticLintDetails::DerivedCarriers {
            triggers,
            missing_carriers,
        } => json!({"triggers": triggers, "missing_carriers": missing_carriers}),
        SemanticLintDetails::ConsumersUnchanged => return value,
        SemanticLintDetails::DeleteLinesProofFailed {
            file_path,
            proof_error,
        } => json!({"file_path": file_path, "proof_error": proof_error}),
        SemanticLintDetails::ProductionSizeGrowth {
            file_path,
            line_count,
            threshold,
            ceiling,
        } => json!({
            "file_path": file_path,
            "line_count": line_count,
            "threshold": threshold,
            "ceiling": ceiling,
        }),
    };
    value["details"] = details;
    value
}

fn symbols_value(result: &SymbolValidationResult) -> Value {
    let status = match result.status {
        SymbolValidationStatus::Passed => "passed",
        SymbolValidationStatus::Failed => "failed",
        SymbolValidationStatus::Skipped => "skipped",
    };
    let issues: Vec<_> = result.issues.iter().map(symbol_issue_value).collect();
    json!({
        "status": status,
        "checked_targets": result.checked_targets,
        "checked_symbols": result.checked_symbols,
        "issues": issues,
    })
}

fn symbol_issue_value(issue: &SymbolValidationIssue) -> Value {
    let mut value = json!({
        "code": issue.code,
        "message": issue.message,
        "blocking": issue.blocking,
    });
    for (key, field) in [
        ("section_id", &issue.section_id),
        ("file_path", &issue.file_path),
        ("symbol", &issue.symbol),
    ] {
        if let Some(text) = field {
            value[key] = json!(text);
        }
    }
    value
}
