//! Every ledger row of the pipeline execution family names the native case that covers it.

use std::collections::BTreeSet;

const HTTP: &str = include_str!("execution_http.rs");
const MCP: &str = include_str!("execution_mcp.rs");
const LEDGER: &str = include_str!("../../../docs/port/ledger.md");

/// The execution tools that the family owns; the definition tools belong to another one.
const TOOLS: [&str; 13] = [
    "approve_pipeline",
    "cancel_pipeline",
    "clear_pipeline_execution_history",
    "evaluate_pipeline",
    "fail_pipeline",
    "get_pipeline_status",
    "get_step_status",
    "list_pipeline_executions",
    "pipeline_eval",
    "reject_pipeline",
    "resume_pipeline",
    "run_pipeline",
    "search_pipeline_executions",
];

const REPLAY: &str = "execution_http_run_list_search_and_detail_replay_recorded_success";
const DECIDE: &str = "execution_http_approve_and_reject_replay_recorded_decisions_and_reuse";

/// The exposed pipelines, one tool each. They have no ledger row, because a hub's own
/// definitions decide which exist.
const EXPOSED: &str = "MCP gobby-workflows:pipeline:<name>";

/// A ledger row, the test file and the case in it, and text of the call the case makes.
const CASES: [(&str, &str, &str, &str); 20] = [
    (
        "HTTP GET /api/pipelines/executions",
        HTTP,
        REPLAY,
        "\"/executions?",
    ),
    (
        "HTTP GET /api/pipelines/executions/search",
        HTTP,
        REPLAY,
        "\"/executions/search?",
    ),
    (
        "HTTP GET /api/pipelines/{execution_id}",
        HTTP,
        REPLAY,
        "http_detail",
    ),
    (
        "HTTP POST /api/pipelines/approve/{token}",
        HTTP,
        DECIDE,
        "\"approve\"",
    ),
    (
        "HTTP POST /api/pipelines/reject/{token}",
        HTTP,
        DECIDE,
        "\"reject\"",
    ),
    (
        "HTTP POST /api/pipelines/run",
        HTTP,
        REPLAY,
        "surface.start(",
    ),
    (
        "MCP gobby-workflows:approve_pipeline",
        MCP,
        "approvals_and_rejections_are_replayed",
        "\"approve\"",
    ),
    (
        "MCP gobby-workflows:cancel_pipeline",
        MCP,
        "a_foreign_cancel_changes_nothing_and_an_owner_cancels",
        "\"cancel_pipeline\"",
    ),
    (
        "MCP gobby-workflows:clear_pipeline_execution_history",
        MCP,
        "clearing_history_touches_only_pythons_rows",
        "\"clear_pipeline_execution_history\"",
    ),
    (
        "MCP gobby-workflows:evaluate_pipeline",
        MCP,
        "definitions_are_evaluated_as_recorded",
        "\"evaluate_pipeline\"",
    ),
    (
        "MCP gobby-workflows:fail_pipeline",
        MCP,
        "a_foreign_cancel_changes_nothing_and_an_owner_cancels",
        "\"fail_pipeline\"",
    ),
    (
        "MCP gobby-workflows:get_pipeline_status",
        MCP,
        "a_run_its_status_and_its_step_status_are_replayed",
        "\"get_pipeline_status\"",
    ),
    (
        "MCP gobby-workflows:get_step_status",
        MCP,
        "a_run_its_status_and_its_step_status_are_replayed",
        "\"get_step_status\"",
    ),
    (
        "MCP gobby-workflows:list_pipeline_executions",
        MCP,
        "lists_and_searches_are_replayed",
        "\"list_pipeline_executions\"",
    ),
    (
        "MCP gobby-workflows:pipeline_eval",
        MCP,
        "text_values_are_coerced_as_python_does",
        "\"pipeline_eval\"",
    ),
    (
        "MCP gobby-workflows:reject_pipeline",
        MCP,
        "approvals_and_rejections_are_replayed",
        "\"reject\"",
    ),
    (
        "MCP gobby-workflows:resume_pipeline",
        MCP,
        "a_failed_run_is_resumed_as_recorded",
        "\"resume_pipeline\"",
    ),
    (
        "MCP gobby-workflows:run_pipeline",
        MCP,
        "a_run_its_status_and_its_step_status_are_replayed",
        "\"run_pipeline\"",
    ),
    (
        "MCP gobby-workflows:search_pipeline_executions",
        MCP,
        "lists_and_searches_are_replayed",
        "\"search_pipeline_executions\"",
    ),
    (
        EXPOSED,
        MCP,
        "an_exposed_pipeline_runs_with_the_callers_context",
        "\"pipeline:synthetic-exposed-inputs\"",
    ),
];

/// Whether the family owns the ledger row `key`.
fn owned(key: &str) -> bool {
    if let Some(tool) = key.strip_prefix("MCP gobby-workflows:") {
        return TOOLS.contains(&tool);
    }
    key.strip_prefix("HTTP ")
        .and_then(|route| route.split_once(' '))
        .and_then(|(_, path)| path.strip_prefix("/api/pipelines"))
        .is_some_and(|rest| !rest.starts_with("/definitions"))
}

#[test]
fn every_owned_ledger_row_names_its_native_case() {
    let rows: BTreeSet<&str> = LEDGER
        .lines()
        .filter_map(|line| line.strip_prefix("| `"))
        .filter_map(|rest| rest.split_once('`').map(|(key, _)| key))
        .filter(|key| owned(key))
        .chain([EXPOSED])
        .collect();
    let named: BTreeSet<&str> = CASES.iter().map(|(key, ..)| *key).collect();
    assert_eq!(named.len(), CASES.len(), "a row is named twice");
    assert_eq!(rows, named, "the ledger rows and the named cases differ");

    for (key, source, case, call) in CASES {
        let body = source
            .split_once(&format!("#[test]\nfn {case}() {{\n"))
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .map(|(body, _)| body)
            .unwrap_or_else(|| panic!("{key}: no test {case}"));
        assert!(body.contains(call), "{key}: {case} makes no such call");
    }
}
