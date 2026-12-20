//! The JSON answer of plan validation. Each expected text is the dictionary Python's
//! `validate_plan_file` returns for the same input, written as JSON with the keys in Python's
//! order and every non-printable character escaped. Python returns those characters raw. Three
//! more differences: the texts for an unreadable plan file and for a failed completion lookup
//! are fixed, and the error for a plan without phases names the contract document.

#![cfg(unix)]

use std::{collections::BTreeSet, ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

use gobby_core::postgres_pool::TransactionError;
use gobby_plans::{
    completed_sections::CompletedSectionsError,
    completion::MissingCompletionIdentity,
    plan_answer::{PlanFileOutcome, plan_answer},
    plan_validation::{PlanValidation, PlanValidationOptions, ReadyForLint},
    semantic_lint::{SemanticLintDetails, SemanticLintIssue, SemanticLintResult},
    symbol_targets::{
        ContextValue, ProjectContext, SymbolIndexStorage, SymbolValidationIssue,
        SymbolValidationResult, SymbolValidationStatus,
    },
    validation::validate_implementation_structure,
};
use regex::Regex;
use serde_json::Value;

/// Run a plan through every stage, with no completed section, project root or code index.
fn answer(path: &Path, plan: &[u8]) -> Value {
    let structure = match validate_implementation_structure(path, plan, None) {
        Ok(structure) => structure,
        Err(errors) => return plan_answer(path, &PlanFileOutcome::Structural(&errors)),
    };
    let ready = ReadyForLint {
        structure,
        completed: BTreeSet::new(),
        executed: BTreeSet::new(),
    };
    let context = ProjectContext {
        id: ContextValue::Text(PROJECT.into()),
        ..ProjectContext::default()
    };
    let validation = ready.validate(
        Some(&context),
        None::<&dyn SymbolIndexStorage>,
        &PlanValidationOptions::default(),
    );
    plan_answer(
        path,
        &PlanFileOutcome::Validated(&ready.structure, &validation),
    )
}

/// Answer for the valid plan with the given stage results.
fn built_answer(validation: &PlanValidation) -> Value {
    let path = Path::new("plan.md");
    let structure =
        validate_implementation_structure(path, VALID, None).expect("the plan is valid");
    plan_answer(path, &PlanFileOutcome::Validated(&structure, validation))
}

/// Compare the text, the `valid` flag and the absence of hidden characters.
fn check(name: &str, actual: &Value, expected: &str) {
    assert_eq!(actual.to_string(), expected, "{name}");
    assert_eq!(
        actual["valid"],
        Value::Bool(expected.starts_with("{\"valid\":true,")),
        "{name}"
    );
    let hidden = Regex::new(r"[\p{C}\p{Z}--\x20]").expect("valid pattern");
    assert_printable(name, actual, &hidden);
}

fn assert_printable(name: &str, value: &Value, hidden: &Regex) {
    match value {
        Value::String(text) => assert!(!hidden.is_match(text), "{name}: {text:?}"),
        Value::Array(items) => items
            .iter()
            .for_each(|item| assert_printable(name, item, hidden)),
        Value::Object(fields) => {
            for (key, item) in fields {
                assert!(!hidden.is_match(key), "{name}: key {key:?}");
                assert_printable(name, item, hidden);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[test]
fn a_plan_answers_as_python_does() {
    for &(name, path, plan, expected) in PLANS {
        check(name, &answer(Path::new(path), plan), expected);
    }
}

#[test]
fn stage_results_answer_as_python_does() {
    for (name, validation, expected) in stage_results() {
        check(name, &built_answer(&validation), expected);
    }
}

#[test]
fn a_missing_plan_file_answers_with_its_path() {
    for &(path, expected) in NOT_FOUND {
        let actual = plan_answer(Path::new(path), &PlanFileOutcome::NotFound);
        check(path, &actual, expected);
    }
}

#[test]
fn a_plan_path_that_is_not_utf8_is_escaped() {
    let path = Path::new(OsStr::from_bytes(NOT_UTF8_PATH));
    let not_found = plan_answer(path, &PlanFileOutcome::NotFound);
    check("not found", &not_found, NOT_UTF8_NOT_FOUND);
    check("valid", &answer(path, VALID), NOT_UTF8_VALID);
}

#[test]
fn an_unreadable_plan_file_answers_with_a_fixed_text() {
    // Python prints the operating system's message here.
    let actual = plan_answer(Path::new("plan.md"), &PlanFileOutcome::Unreadable);
    check("unreadable", &actual, UNREADABLE);
}

#[test]
fn an_unavailable_completion_lookup_answers_with_a_fixed_text() {
    let path = Path::new("plan.md");
    let identity = CompletedSectionsError::Identity(MissingCompletionIdentity);
    let actual = plan_answer(path, &PlanFileOutcome::ExemptionsUnavailable(&identity));
    check("no identity", &actual, NO_IDENTITY);

    // Python adds the database error here.
    let lookup = CompletedSectionsError::OwnersUnavailable(TransactionError::Aborted);
    let actual = plan_answer(path, &PlanFileOutcome::ExemptionsUnavailable(&lookup));
    check("lookup failed", &actual, LOOKUP_FAILED);
}

const PROJECT: &str = "10000000-0000-0000-0000-000000000001";
const VALID: &[u8] = b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n\nTargets:\n- `src/a.py::*` \xe2\x80\x94 scope-reason: generated\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n";

/// Every kind of character the answer escapes.
const HOSTILE: &str = "a\u{1b}\u{85}\u{202e}\u{200b}\u{2028}\u{e0041}\n\u{9}\u{7f}\u{ad}\u{61c}z";

/// Python holds each stray byte as a lone surrogate, shown here as its repr escape.
const NOT_UTF8_PATH: &[u8] = b"a\xff\xe2\x82/b\xc3.md";
const NOT_UTF8_NOT_FOUND: &str = "{\"valid\":false,\"errors\":[\"Plan file not found: a\\\\udcff\\\\udce2\\\\udc82/b\\\\udcc3.md\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}";
const NOT_UTF8_VALID: &str = "{\"valid\":true,\"path\":\"a\\\\udcff\\\\udce2\\\\udc82/b\\\\udcc3.md\",\"phase_count\":1,\"phases\":{\"1\":\"Setup\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[\"production-size-growth skipped: no project root\"],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[{\"code\":\"symbol_index_unavailable\",\"message\":\"Symbol validation skipped: unavailable project context requires id and project_path, code index\",\"blocking\":false}]}}";
const UNREADABLE: &str = "{\"valid\":false,\"errors\":[\"Plan file is not contract-conforming: the plan file cannot be read\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}";
const NO_IDENTITY: &str = "{\"valid\":false,\"condition\":\"completed_section_exemptions_unavailable\",\"errors\":[\"completed-section exemptions unavailable: no project or plan identity\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}";
const LOOKUP_FAILED: &str = "{\"valid\":false,\"condition\":\"completed_section_exemptions_unavailable\",\"errors\":[\"completed-section exemptions unavailable: task lookup failed\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}";

/// Plan path and expected answer.
const NOT_FOUND: &[(&str, &str)] = &[
    (
        "plan.md",
        "{\"valid\":false,\"errors\":[\"Plan file not found: plan.md\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}",
    ),
    (
        "/abs//plans/./x.md",
        "{\"valid\":false,\"errors\":[\"Plan file not found: /abs/plans/x.md\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}",
    ),
    (
        "",
        "{\"valid\":false,\"errors\":[\"Plan file not found: .\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}",
    ),
    (
        "a\u{1b}\u{85}\u{202e}\u{200b}\u{2028}\u{e0041}\n\u{9}\u{7f}\u{ad}\u{61c}z.md",
        "{\"valid\":false,\"errors\":[\"Plan file not found: a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz.md\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}",
    ),
];

/// Name, plan path, plan bytes, expected answer.
const PLANS: &[(&str, &str, &[u8], &str)] = &[
("a valid plan", "plan.md", b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n\nTargets:\n- `src/a.py::*` \xe2\x80\x94 scope-reason: generated\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n", "{\"valid\":true,\"path\":\"plan.md\",\"phase_count\":1,\"phases\":{\"1\":\"Setup\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[\"production-size-growth skipped: no project root\"],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[{\"code\":\"symbol_index_unavailable\",\"message\":\"Symbol validation skipped: unavailable project context requires id and project_path, code index\",\"blocking\":false}]}}"),
("a valid plan under a path to normalize", "./a//b/./c.md", b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n\nTargets:\n- `src/a.py::*` \xe2\x80\x94 scope-reason: generated\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n", "{\"valid\":true,\"path\":\"a/b/c.md\",\"phase_count\":1,\"phases\":{\"1\":\"Setup\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[\"production-size-growth skipped: no project root\"],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[{\"code\":\"symbol_index_unavailable\",\"message\":\"Symbol validation skipped: unavailable project context requires id and project_path, code index\",\"blocking\":false}]}}"),
("phases keep document order", "plan.md", b"**Plan ID:** task-1\n## P2 Two\nkind: framing\n## P10 Ten\nkind: framing\n## P1 One\nkind: framing\n### A1 Work\nkind: deliverable\n\nTargets:\n- `src/a.py::*` \xe2\x80\x94 scope-reason: generated\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n", "{\"valid\":true,\"path\":\"plan.md\",\"phase_count\":3,\"phases\":{\"2\":\"Two\",\"10\":\"Ten\",\"1\":\"One\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[\"production-size-growth skipped: no project root\"],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[{\"code\":\"symbol_index_unavailable\",\"message\":\"Symbol validation skipped: unavailable project context requires id and project_path, code index\",\"blocking\":false}]}}"),
("a repeated phase keeps its place and takes the last title", "plan.md", b"**Plan ID:** task-1\n## P2 Two\nkind: framing\n## P01 Old\nkind: framing\n## P10 Ten\nkind: framing\n## P1 New\nkind: framing\n## P0 Zero\nkind: framing\n### A1 Work\nkind: deliverable\n\nTargets:\n- `src/a.py::*` \xe2\x80\x94 scope-reason: generated\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n", "{\"valid\":true,\"path\":\"plan.md\",\"phase_count\":4,\"phases\":{\"2\":\"Two\",\"1\":\"New\",\"10\":\"Ten\",\"0\":\"Zero\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[\"production-size-growth skipped: no project root\"],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[{\"code\":\"symbol_index_unavailable\",\"message\":\"Symbol validation skipped: unavailable project context requires id and project_path, code index\",\"blocking\":false}]}}"),
("quotes and non-ASCII text in a title", "plan.md", b"**Plan ID:** task-1\n## P1 Say \"hi\" \\ caf\xc3\xa9 \xf0\x9f\x98\x80\nkind: framing\n### A1 Work\nkind: deliverable\n\nTargets:\n- `src/a.py::*` \xe2\x80\x94 scope-reason: generated\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n", "{\"valid\":true,\"path\":\"plan.md\",\"phase_count\":1,\"phases\":{\"1\":\"Say \\\"hi\\\" \\\\ café 😀\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[\"production-size-growth skipped: no project root\"],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[{\"code\":\"symbol_index_unavailable\",\"message\":\"Symbol validation skipped: unavailable project context requires id and project_path, code index\",\"blocking\":false}]}}"),
("hidden characters in a title", "plan.md", b"**Plan ID:** task-1\n## P1 a\x1b\xe2\x80\xae\xe2\x80\x8b\xf3\xa0\x81\x81\x7f\xc2\xad\xd8\x9cz\nkind: framing\n### A1 Work\nkind: deliverable\n\nTargets:\n- `src/a.py::*` \xe2\x80\x94 scope-reason: generated\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n", "{\"valid\":true,\"path\":\"plan.md\",\"phase_count\":1,\"phases\":{\"1\":\"a\\\\x1b\\\\u202e\\\\u200b\\\\U000e0041\\\\x7f\\\\xad\\\\u061cz\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[\"production-size-growth skipped: no project root\"],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[{\"code\":\"symbol_index_unavailable\",\"message\":\"Symbol validation skipped: unavailable project context requires id and project_path, code index\",\"blocking\":false}]}}"),
("hidden characters in a valid plan's path", "a\u{1b}\u{85}\u{202e}\u{200b}\u{2028}\u{e0041}\n\u{9}\u{7f}\u{ad}\u{61c}z.md", b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n\nTargets:\n- `src/a.py::*` \xe2\x80\x94 scope-reason: generated\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n", "{\"valid\":true,\"path\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz.md\",\"phase_count\":1,\"phases\":{\"1\":\"Setup\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[\"production-size-growth skipped: no project root\"],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[{\"code\":\"symbol_index_unavailable\",\"message\":\"Symbol validation skipped: unavailable project context requires id and project_path, code index\",\"blocking\":false}]}}"),
("a path missing from the targets", "plan.md", b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n", "{\"valid\":false,\"errors\":[\"target-coverage: section A1: line 4: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/a.py. Inventory entries must directly follow the Target/Targets line with no blank line between them — a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.\"],\"warnings\":[\"production-size-growth skipped: no project root\"],\"semantic_lint\":{\"valid\":false,\"issues\":[{\"code\":\"target-coverage\",\"section_id\":\"A1\",\"message\":\"concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/a.py. Inventory entries must directly follow the Target/Targets line with no blank line between them — a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.\",\"line\":4,\"details\":{\"missing_paths\":[\"src/a.py\"],\"targets\":[]}}],\"warnings\":[\"production-size-growth skipped: no project root\"]},\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}"),
("a missing plan id", "plan.md", b"## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n\nTargets:\n- `src/a.py::*` \xe2\x80\x94 scope-reason: generated\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n", "{\"valid\":false,\"errors\":[\"implementation plans must declare a real **Plan ID:**; missing or literal 'unknown' Plan IDs would produce covers:unknown:* labels\"],\"warnings\":[\"implementation plans must declare a real **Plan ID:**; missing or literal 'unknown' Plan IDs would produce covers:unknown:* labels\"],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}"),
("no deliverables", "plan.md", b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n", "{\"valid\":false,\"errors\":[\"Plan file has no kind: deliverable sections: plan.md\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}"),
("no phases", "plan.md", b"**Plan ID:** task-1\n### A1 Work\nkind: deliverable\n\nTargets:\n- `src/a.py::*` \xe2\x80\x94 scope-reason: generated\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n", "{\"valid\":false,\"errors\":[\"Plan has deliverable sections but no phase sections. Phases must use canonical IDs matching ^P\\\\d+$ (e.g. `## P1: Setup`). Headings like `## Phase 1: Setup` or `## 1: Setup` are silently dropped by the parser and cannot anchor expansion. See docs/contracts/plan-coverage.md.\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}"),
("two structural errors", "plan.md", b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n\nTargets:\n- `src/a.py::*` \xe2\x80\x94 scope-reason: generated\n\n**Acceptance:**\n- A1.1 - file: src/a.py\n### A2 Work\ntext\n### A3 Work\ntext\n", "{\"valid\":false,\"errors\":[\"Plan file is not contract-conforming: plan.md: line 12: missing kind: front-matter; line 14: missing kind: front-matter\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}"),
("hidden characters in a structural error", "a\u{1b}\u{85}\u{202e}\u{200b}\u{2028}\u{e0041}\n\u{9}\u{7f}\u{ad}\u{61c}z.md", b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n", "{\"valid\":false,\"errors\":[\"Plan file has no kind: deliverable sections: a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz.md\"],\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}"),
];

/// Name, stage results, expected answer.
fn stage_results() -> Vec<(&'static str, PlanValidation, &'static str)> {
    vec![
        (
            "every lint detail",
            PlanValidation {
                semantic_lint: SemanticLintResult {
                    issues: vec![
                        SemanticLintIssue {
                            code: "code-0",
                            section_id: "x".into(),
                            message: "x".into(),
                            line: Some(10),
                            details: SemanticLintDetails::TargetCoverage {
                                missing_paths: vec!["x".into(), "b.py".into()],
                                targets: vec!["x".into()],
                            },
                        },
                        SemanticLintIssue {
                            code: "code-1",
                            section_id: "x".into(),
                            message: "x".into(),
                            line: Some(11),
                            details: SemanticLintDetails::TableRowDecomposition {
                                table_data_rows: 5,
                                acceptance_items: 2,
                                missing_rows: 3,
                            },
                        },
                        SemanticLintIssue {
                            code: "code-2",
                            section_id: "x".into(),
                            message: "x".into(),
                            line: None,
                            details: SemanticLintDetails::UnresolvedDependency {
                                reference: "x".into(),
                            },
                        },
                        SemanticLintIssue {
                            code: "code-3",
                            section_id: "x".into(),
                            message: "x".into(),
                            line: Some(13),
                            details: SemanticLintDetails::SharedTargetOrdering {
                                file_path: "x".into(),
                                sections: ["x".into(), "A2".into()],
                            },
                        },
                        SemanticLintIssue {
                            code: "code-4",
                            section_id: "x".into(),
                            message: "x".into(),
                            line: Some(14),
                            details: SemanticLintDetails::DerivedCarriers {
                                triggers: vec!["x".into()],
                                missing_carriers: vec!["x".into()],
                            },
                        },
                        SemanticLintIssue {
                            code: "code-5",
                            section_id: "x".into(),
                            message: "x".into(),
                            line: Some(15),
                            details: SemanticLintDetails::ConsumersUnchanged,
                        },
                        SemanticLintIssue {
                            code: "code-6",
                            section_id: "x".into(),
                            message: "x".into(),
                            line: Some(16),
                            details: SemanticLintDetails::DeleteLinesProofFailed {
                                file_path: Some("x".into()),
                                proof_error: "x".into(),
                            },
                        },
                        SemanticLintIssue {
                            code: "code-7",
                            section_id: "x".into(),
                            message: "x".into(),
                            line: Some(17),
                            details: SemanticLintDetails::DeleteLinesProofFailed {
                                file_path: None,
                                proof_error: "x".into(),
                            },
                        },
                        SemanticLintIssue {
                            code: "code-8",
                            section_id: "x".into(),
                            message: "x".into(),
                            line: Some(18),
                            details: SemanticLintDetails::ProductionSizeGrowth {
                                file_path: "x".into(),
                                line_count: 990,
                                threshold: 850,
                                ceiling: 1000,
                            },
                        },
                    ],
                    warnings: vec![],
                },
                symbol_validation: SymbolValidationResult {
                    status: SymbolValidationStatus::Skipped,
                    checked_targets: vec![],
                    checked_symbols: vec![],
                    issues: vec![],
                },
            },
            "{\"valid\":false,\"errors\":[\"code-0: section x: line 10: x\",\"code-1: section x: line 11: x\",\"code-2: section x: x\",\"code-3: section x: line 13: x\",\"code-4: section x: line 14: x\",\"code-5: section x: line 15: x\",\"code-6: section x: line 16: x\",\"code-7: section x: line 17: x\",\"code-8: section x: line 18: x\"],\"warnings\":[],\"semantic_lint\":{\"valid\":false,\"issues\":[{\"code\":\"code-0\",\"section_id\":\"x\",\"message\":\"x\",\"line\":10,\"details\":{\"missing_paths\":[\"x\",\"b.py\"],\"targets\":[\"x\"]}},{\"code\":\"code-1\",\"section_id\":\"x\",\"message\":\"x\",\"line\":11,\"details\":{\"table_data_rows\":5,\"acceptance_items\":2,\"missing_rows\":3}},{\"code\":\"code-2\",\"section_id\":\"x\",\"message\":\"x\",\"details\":{\"reference\":\"x\"}},{\"code\":\"code-3\",\"section_id\":\"x\",\"message\":\"x\",\"line\":13,\"details\":{\"file_path\":\"x\",\"sections\":[\"x\",\"A2\"]}},{\"code\":\"code-4\",\"section_id\":\"x\",\"message\":\"x\",\"line\":14,\"details\":{\"triggers\":[\"x\"],\"missing_carriers\":[\"x\"]}},{\"code\":\"code-5\",\"section_id\":\"x\",\"message\":\"x\",\"line\":15},{\"code\":\"code-6\",\"section_id\":\"x\",\"message\":\"x\",\"line\":16,\"details\":{\"file_path\":\"x\",\"proof_error\":\"x\"}},{\"code\":\"code-7\",\"section_id\":\"x\",\"message\":\"x\",\"line\":17,\"details\":{\"file_path\":null,\"proof_error\":\"x\"}},{\"code\":\"code-8\",\"section_id\":\"x\",\"message\":\"x\",\"line\":18,\"details\":{\"file_path\":\"x\",\"line_count\":990,\"threshold\":850,\"ceiling\":1000}}]},\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}",
        ),
        (
            "hidden characters in every lint field",
            PlanValidation {
                semantic_lint: SemanticLintResult {
                    issues: vec![
                        SemanticLintIssue {
                            code: "code-0",
                            section_id: HOSTILE.into(),
                            message: HOSTILE.into(),
                            line: Some(10),
                            details: SemanticLintDetails::TargetCoverage {
                                missing_paths: vec![HOSTILE.into(), "b.py".into()],
                                targets: vec![HOSTILE.into()],
                            },
                        },
                        SemanticLintIssue {
                            code: "code-1",
                            section_id: HOSTILE.into(),
                            message: HOSTILE.into(),
                            line: Some(11),
                            details: SemanticLintDetails::TableRowDecomposition {
                                table_data_rows: 5,
                                acceptance_items: 2,
                                missing_rows: 3,
                            },
                        },
                        SemanticLintIssue {
                            code: "code-2",
                            section_id: HOSTILE.into(),
                            message: HOSTILE.into(),
                            line: None,
                            details: SemanticLintDetails::UnresolvedDependency {
                                reference: HOSTILE.into(),
                            },
                        },
                        SemanticLintIssue {
                            code: "code-3",
                            section_id: HOSTILE.into(),
                            message: HOSTILE.into(),
                            line: Some(13),
                            details: SemanticLintDetails::SharedTargetOrdering {
                                file_path: HOSTILE.into(),
                                sections: [HOSTILE.into(), "A2".into()],
                            },
                        },
                        SemanticLintIssue {
                            code: "code-4",
                            section_id: HOSTILE.into(),
                            message: HOSTILE.into(),
                            line: Some(14),
                            details: SemanticLintDetails::DerivedCarriers {
                                triggers: vec![HOSTILE.into()],
                                missing_carriers: vec![HOSTILE.into()],
                            },
                        },
                        SemanticLintIssue {
                            code: "code-5",
                            section_id: HOSTILE.into(),
                            message: HOSTILE.into(),
                            line: Some(15),
                            details: SemanticLintDetails::ConsumersUnchanged,
                        },
                        SemanticLintIssue {
                            code: "code-6",
                            section_id: HOSTILE.into(),
                            message: HOSTILE.into(),
                            line: Some(16),
                            details: SemanticLintDetails::DeleteLinesProofFailed {
                                file_path: Some(HOSTILE.into()),
                                proof_error: HOSTILE.into(),
                            },
                        },
                        SemanticLintIssue {
                            code: "code-7",
                            section_id: HOSTILE.into(),
                            message: HOSTILE.into(),
                            line: Some(17),
                            details: SemanticLintDetails::DeleteLinesProofFailed {
                                file_path: None,
                                proof_error: HOSTILE.into(),
                            },
                        },
                        SemanticLintIssue {
                            code: "code-8",
                            section_id: HOSTILE.into(),
                            message: HOSTILE.into(),
                            line: Some(18),
                            details: SemanticLintDetails::ProductionSizeGrowth {
                                file_path: HOSTILE.into(),
                                line_count: 990,
                                threshold: 850,
                                ceiling: 1000,
                            },
                        },
                    ],
                    warnings: vec![HOSTILE.into()],
                },
                symbol_validation: SymbolValidationResult {
                    status: SymbolValidationStatus::Skipped,
                    checked_targets: vec![],
                    checked_symbols: vec![],
                    issues: vec![],
                },
            },
            "{\"valid\":false,\"errors\":[\"code-0: section a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz: line 10: a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"code-1: section a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz: line 11: a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"code-2: section a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz: a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"code-3: section a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz: line 13: a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"code-4: section a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz: line 14: a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"code-5: section a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz: line 15: a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"code-6: section a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz: line 16: a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"code-7: section a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz: line 17: a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"code-8: section a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz: line 18: a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"],\"warnings\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"],\"semantic_lint\":{\"valid\":false,\"issues\":[{\"code\":\"code-0\",\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"line\":10,\"details\":{\"missing_paths\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"b.py\"],\"targets\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"]}},{\"code\":\"code-1\",\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"line\":11,\"details\":{\"table_data_rows\":5,\"acceptance_items\":2,\"missing_rows\":3}},{\"code\":\"code-2\",\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"details\":{\"reference\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"}},{\"code\":\"code-3\",\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"line\":13,\"details\":{\"file_path\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"sections\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"A2\"]}},{\"code\":\"code-4\",\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"line\":14,\"details\":{\"triggers\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"],\"missing_carriers\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"]}},{\"code\":\"code-5\",\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"line\":15},{\"code\":\"code-6\",\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"line\":16,\"details\":{\"file_path\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"proof_error\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"}},{\"code\":\"code-7\",\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"line\":17,\"details\":{\"file_path\":null,\"proof_error\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"}},{\"code\":\"code-8\",\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"line\":18,\"details\":{\"file_path\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"line_count\":990,\"threshold\":850,\"ceiling\":1000}}],\"warnings\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"]},\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}",
        ),
        (
            "a lint failure with warnings",
            PlanValidation {
                semantic_lint: SemanticLintResult {
                    issues: vec![SemanticLintIssue {
                        code: "code-0",
                        section_id: "x".into(),
                        message: "x".into(),
                        line: Some(10),
                        details: SemanticLintDetails::TargetCoverage {
                            missing_paths: vec!["x".into(), "b.py".into()],
                            targets: vec!["x".into()],
                        },
                    }],
                    warnings: vec!["w1".into(), "w2".into()],
                },
                symbol_validation: SymbolValidationResult {
                    status: SymbolValidationStatus::Skipped,
                    checked_targets: vec![],
                    checked_symbols: vec![],
                    issues: vec![],
                },
            },
            "{\"valid\":false,\"errors\":[\"code-0: section x: line 10: x\"],\"warnings\":[\"w1\",\"w2\"],\"semantic_lint\":{\"valid\":false,\"issues\":[{\"code\":\"code-0\",\"section_id\":\"x\",\"message\":\"x\",\"line\":10,\"details\":{\"missing_paths\":[\"x\",\"b.py\"],\"targets\":[\"x\"]}}],\"warnings\":[\"w1\",\"w2\"]},\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}",
        ),
        (
            "no issues and no warnings",
            PlanValidation {
                semantic_lint: SemanticLintResult {
                    issues: vec![],
                    warnings: vec![],
                },
                symbol_validation: SymbolValidationResult {
                    status: SymbolValidationStatus::Passed,
                    checked_targets: vec!["src/a.py::run".into()],
                    checked_symbols: vec!["run".into()],
                    issues: vec![],
                },
            },
            "{\"valid\":true,\"path\":\"plan.md\",\"phase_count\":1,\"phases\":{\"1\":\"Setup\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[],\"symbol_validation\":{\"status\":\"passed\",\"checked_targets\":[\"src/a.py::run\"],\"checked_symbols\":[\"run\"],\"issues\":[]}}",
        ),
        (
            "every symbol field, failed",
            PlanValidation {
                semantic_lint: SemanticLintResult {
                    issues: vec![],
                    warnings: vec![],
                },
                symbol_validation: SymbolValidationResult {
                    status: SymbolValidationStatus::Failed,
                    checked_targets: vec![],
                    checked_symbols: vec![],
                    issues: vec![
                        SymbolValidationIssue {
                            code: "target_symbol_unresolved",
                            message: "x".into(),
                            section_id: None,
                            file_path: None,
                            symbol: None,
                            blocking: true,
                        },
                        SymbolValidationIssue {
                            code: "target_symbol_ambiguous",
                            message: "x".into(),
                            section_id: Some("x".into()),
                            file_path: None,
                            symbol: None,
                            blocking: true,
                        },
                        SymbolValidationIssue {
                            code: "target_scope_conflict",
                            message: "x".into(),
                            section_id: None,
                            file_path: Some("x".into()),
                            symbol: None,
                            blocking: true,
                        },
                        SymbolValidationIssue {
                            code: "target_uuid_forbidden",
                            message: "x".into(),
                            section_id: None,
                            file_path: None,
                            symbol: Some("x".into()),
                            blocking: true,
                        },
                        SymbolValidationIssue {
                            code: "consumer-coverage",
                            message: "x".into(),
                            section_id: Some("x".into()),
                            file_path: Some("x".into()),
                            symbol: Some("x".into()),
                            blocking: true,
                        },
                    ],
                },
            },
            "{\"valid\":false,\"errors\":[\"x\",\"x\",\"x\",\"x\",\"x\"],\"warnings\":[],\"semantic_lint\":{\"valid\":true,\"issues\":[]},\"symbol_validation\":{\"status\":\"failed\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[{\"code\":\"target_symbol_unresolved\",\"message\":\"x\",\"blocking\":true},{\"code\":\"target_symbol_ambiguous\",\"message\":\"x\",\"blocking\":true,\"section_id\":\"x\"},{\"code\":\"target_scope_conflict\",\"message\":\"x\",\"blocking\":true,\"file_path\":\"x\"},{\"code\":\"target_uuid_forbidden\",\"message\":\"x\",\"blocking\":true,\"symbol\":\"x\"},{\"code\":\"consumer-coverage\",\"message\":\"x\",\"blocking\":true,\"section_id\":\"x\",\"file_path\":\"x\",\"symbol\":\"x\"}]}}",
        ),
        (
            "every symbol field, advisory",
            PlanValidation {
                semantic_lint: SemanticLintResult {
                    issues: vec![],
                    warnings: vec![],
                },
                symbol_validation: SymbolValidationResult {
                    status: SymbolValidationStatus::Passed,
                    checked_targets: vec![],
                    checked_symbols: vec![],
                    issues: vec![
                        SymbolValidationIssue {
                            code: "target_symbol_unresolved",
                            message: "x".into(),
                            section_id: None,
                            file_path: None,
                            symbol: None,
                            blocking: false,
                        },
                        SymbolValidationIssue {
                            code: "target_symbol_ambiguous",
                            message: "x".into(),
                            section_id: Some("x".into()),
                            file_path: None,
                            symbol: None,
                            blocking: false,
                        },
                        SymbolValidationIssue {
                            code: "target_scope_conflict",
                            message: "x".into(),
                            section_id: None,
                            file_path: Some("x".into()),
                            symbol: None,
                            blocking: false,
                        },
                        SymbolValidationIssue {
                            code: "target_uuid_forbidden",
                            message: "x".into(),
                            section_id: None,
                            file_path: None,
                            symbol: Some("x".into()),
                            blocking: false,
                        },
                        SymbolValidationIssue {
                            code: "consumer-coverage",
                            message: "x".into(),
                            section_id: Some("x".into()),
                            file_path: Some("x".into()),
                            symbol: Some("x".into()),
                            blocking: false,
                        },
                    ],
                },
            },
            "{\"valid\":true,\"path\":\"plan.md\",\"phase_count\":1,\"phases\":{\"1\":\"Setup\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[\"x\"],\"symbol_validation\":{\"status\":\"passed\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[{\"code\":\"target_symbol_unresolved\",\"message\":\"x\",\"blocking\":false},{\"code\":\"target_symbol_ambiguous\",\"message\":\"x\",\"blocking\":false,\"section_id\":\"x\"},{\"code\":\"target_scope_conflict\",\"message\":\"x\",\"blocking\":false,\"file_path\":\"x\"},{\"code\":\"target_uuid_forbidden\",\"message\":\"x\",\"blocking\":false,\"symbol\":\"x\"},{\"code\":\"consumer-coverage\",\"message\":\"x\",\"blocking\":false,\"section_id\":\"x\",\"file_path\":\"x\",\"symbol\":\"x\"}]}}",
        ),
        (
            "hidden characters in every symbol field, failed",
            PlanValidation {
                semantic_lint: SemanticLintResult {
                    issues: vec![],
                    warnings: vec![HOSTILE.into()],
                },
                symbol_validation: SymbolValidationResult {
                    status: SymbolValidationStatus::Failed,
                    checked_targets: vec![HOSTILE.into()],
                    checked_symbols: vec![HOSTILE.into()],
                    issues: vec![
                        SymbolValidationIssue {
                            code: "target_symbol_unresolved",
                            message: HOSTILE.into(),
                            section_id: None,
                            file_path: None,
                            symbol: None,
                            blocking: true,
                        },
                        SymbolValidationIssue {
                            code: "target_symbol_ambiguous",
                            message: HOSTILE.into(),
                            section_id: Some(HOSTILE.into()),
                            file_path: None,
                            symbol: None,
                            blocking: true,
                        },
                        SymbolValidationIssue {
                            code: "target_scope_conflict",
                            message: HOSTILE.into(),
                            section_id: None,
                            file_path: Some(HOSTILE.into()),
                            symbol: None,
                            blocking: true,
                        },
                        SymbolValidationIssue {
                            code: "target_uuid_forbidden",
                            message: HOSTILE.into(),
                            section_id: None,
                            file_path: None,
                            symbol: Some(HOSTILE.into()),
                            blocking: true,
                        },
                        SymbolValidationIssue {
                            code: "consumer-coverage",
                            message: HOSTILE.into(),
                            section_id: Some(HOSTILE.into()),
                            file_path: Some(HOSTILE.into()),
                            symbol: Some(HOSTILE.into()),
                            blocking: true,
                        },
                    ],
                },
            },
            "{\"valid\":false,\"errors\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"],\"warnings\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"],\"semantic_lint\":{\"valid\":true,\"issues\":[],\"warnings\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"]},\"symbol_validation\":{\"status\":\"failed\",\"checked_targets\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"],\"checked_symbols\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"],\"issues\":[{\"code\":\"target_symbol_unresolved\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"blocking\":true},{\"code\":\"target_symbol_ambiguous\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"blocking\":true,\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"},{\"code\":\"target_scope_conflict\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"blocking\":true,\"file_path\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"},{\"code\":\"target_uuid_forbidden\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"blocking\":true,\"symbol\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"},{\"code\":\"consumer-coverage\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"blocking\":true,\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"file_path\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"symbol\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"}]}}",
        ),
        (
            "hidden characters in every symbol field, advisory",
            PlanValidation {
                semantic_lint: SemanticLintResult {
                    issues: vec![],
                    warnings: vec![HOSTILE.into()],
                },
                symbol_validation: SymbolValidationResult {
                    status: SymbolValidationStatus::Passed,
                    checked_targets: vec![HOSTILE.into()],
                    checked_symbols: vec![HOSTILE.into()],
                    issues: vec![
                        SymbolValidationIssue {
                            code: "target_symbol_unresolved",
                            message: HOSTILE.into(),
                            section_id: None,
                            file_path: None,
                            symbol: None,
                            blocking: false,
                        },
                        SymbolValidationIssue {
                            code: "target_symbol_ambiguous",
                            message: HOSTILE.into(),
                            section_id: Some(HOSTILE.into()),
                            file_path: None,
                            symbol: None,
                            blocking: false,
                        },
                        SymbolValidationIssue {
                            code: "target_scope_conflict",
                            message: HOSTILE.into(),
                            section_id: None,
                            file_path: Some(HOSTILE.into()),
                            symbol: None,
                            blocking: false,
                        },
                        SymbolValidationIssue {
                            code: "target_uuid_forbidden",
                            message: HOSTILE.into(),
                            section_id: None,
                            file_path: None,
                            symbol: Some(HOSTILE.into()),
                            blocking: false,
                        },
                        SymbolValidationIssue {
                            code: "consumer-coverage",
                            message: HOSTILE.into(),
                            section_id: Some(HOSTILE.into()),
                            file_path: Some(HOSTILE.into()),
                            symbol: Some(HOSTILE.into()),
                            blocking: false,
                        },
                    ],
                },
            },
            "{\"valid\":true,\"path\":\"plan.md\",\"phase_count\":1,\"phases\":{\"1\":\"Setup\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"],\"symbol_validation\":{\"status\":\"passed\",\"checked_targets\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"],\"checked_symbols\":[\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"],\"issues\":[{\"code\":\"target_symbol_unresolved\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"blocking\":false},{\"code\":\"target_symbol_ambiguous\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"blocking\":false,\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"},{\"code\":\"target_scope_conflict\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"blocking\":false,\"file_path\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"},{\"code\":\"target_uuid_forbidden\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"blocking\":false,\"symbol\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"},{\"code\":\"consumer-coverage\",\"message\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"blocking\":false,\"section_id\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"file_path\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\",\"symbol\":\"a\\\\x1b\\\\x85\\\\u202e\\\\u200b\\\\u2028\\\\U000e0041\\\\n\\\\t\\\\x7f\\\\xad\\\\u061cz\"}]}}",
        ),
        (
            "lint warnings come before consumer warnings",
            PlanValidation {
                semantic_lint: SemanticLintResult {
                    issues: vec![],
                    warnings: vec!["lint two".into(), "lint one".into()],
                },
                symbol_validation: SymbolValidationResult {
                    status: SymbolValidationStatus::Failed,
                    checked_targets: vec![],
                    checked_symbols: vec![],
                    issues: vec![
                        SymbolValidationIssue {
                            code: "consumer-coverage",
                            message: "consumer two".into(),
                            section_id: None,
                            file_path: None,
                            symbol: None,
                            blocking: false,
                        },
                        SymbolValidationIssue {
                            code: "symbol_index_stale",
                            message: "left out of the warnings".into(),
                            section_id: None,
                            file_path: None,
                            symbol: None,
                            blocking: false,
                        },
                        SymbolValidationIssue {
                            code: "target_symbol_unresolved",
                            message: "blocks".into(),
                            section_id: None,
                            file_path: None,
                            symbol: None,
                            blocking: true,
                        },
                        SymbolValidationIssue {
                            code: "consumer-coverage",
                            message: "consumer one".into(),
                            section_id: None,
                            file_path: None,
                            symbol: None,
                            blocking: false,
                        },
                    ],
                },
            },
            "{\"valid\":false,\"errors\":[\"blocks\"],\"warnings\":[\"lint two\",\"lint one\",\"consumer two\",\"consumer one\"],\"semantic_lint\":{\"valid\":true,\"issues\":[],\"warnings\":[\"lint two\",\"lint one\"]},\"symbol_validation\":{\"status\":\"failed\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[{\"code\":\"consumer-coverage\",\"message\":\"consumer two\",\"blocking\":false},{\"code\":\"symbol_index_stale\",\"message\":\"left out of the warnings\",\"blocking\":false},{\"code\":\"target_symbol_unresolved\",\"message\":\"blocks\",\"blocking\":true},{\"code\":\"consumer-coverage\",\"message\":\"consumer one\",\"blocking\":false}]}}",
        ),
        (
            "skipped symbols",
            PlanValidation {
                semantic_lint: SemanticLintResult {
                    issues: vec![],
                    warnings: vec![],
                },
                symbol_validation: SymbolValidationResult {
                    status: SymbolValidationStatus::Skipped,
                    checked_targets: vec![],
                    checked_symbols: vec![],
                    issues: vec![],
                },
            },
            "{\"valid\":true,\"path\":\"plan.md\",\"phase_count\":1,\"phases\":{\"1\":\"Setup\"},\"deliverable_count\":1,\"contract_plan\":true,\"warnings\":[],\"symbol_validation\":{\"status\":\"skipped\",\"checked_targets\":[],\"checked_symbols\":[],\"issues\":[]}}",
        ),
    ]
}
