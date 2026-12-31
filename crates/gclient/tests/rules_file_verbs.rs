//! Python rules CLI argument and file checks at the native operator entry point.

use crate::config_verb::{assert_exit, text, OperatorProgram};
use crate::mock_daemon::MockDaemon;

const TOKEN: &str = "rule-fixture-operator";

#[tokio::test]
async fn import_rejects_missing_files_and_unsupported_extensions_before_io() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    std::fs::write(program.cwd().join("rules.txt"), "rules: {}\n").expect("write rule fixture");

    for (file, diagnostic) in [
        ("missing.yaml", "File not found: missing.yaml\n"),
        (
            "rules.txt",
            "Rule file must have .yaml or .yml extension.\n",
        ),
    ] {
        let output = program
            .run(daemon.url(), Some(TOKEN), &["rules", "import", file])
            .await;
        assert_exit(&output, 1);
        assert!(output.stdout.is_empty());
        assert_eq!(text(&output.stderr), diagnostic);
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn export_help_exposes_the_group_selector_without_io() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let output = program
        .run(daemon.url(), Some(TOKEN), &["rules", "export", "--help"])
        .await;
    assert_exit(&output, 0);
    let help = text(&output.stdout);
    assert!(
        help.contains("Usage: gobby rules export [OPTIONS]"),
        "{help}"
    );
    assert!(help.contains("-g, --group"), "{help}");
    assert!(output.stderr.is_empty());
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn audit_rejects_a_non_integer_limit_without_io() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["rules", "audit", "-n", "many", "--json"],
        )
        .await;
    assert_exit(&output, 2);
    let error = text(&output.stderr);
    assert!(
        error.contains("Usage: gobby rules audit [OPTIONS]"),
        "{error}"
    );
    assert!(error.contains("'many' is not a valid integer"), "{error}");
    assert!(output.stdout.is_empty());
    assert!(daemon.requests().is_empty());
}

const IMPORT: &str = "/api/rules/import";
const EXPORT: &str = "/api/rules?view=export";
const AUDIT: &str = "/api/rules/audit/entries";
const SESSION: &str = "2a400000-0000-4000-8000-000000000101";

#[tokio::test]
async fn import_sends_local_yaml_and_prints_the_registry_scope_and_counts() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let yaml = "rules: {}\n";
    std::fs::write(program.cwd().join("rules.YML"), yaml).expect("write input");
    daemon.enqueue(
        "POST",
        IMPORT,
        200,
        serde_json::json!({"synced": 0, "updated": 0, "errors": [], "project_id": null}),
    );

    let output = program
        .run(daemon.url(), Some(TOKEN), &["rules", "import", "rules.YML"])
        .await;
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        "Imported rules: 0 new, 0 updated (global)\n"
    );
    assert!(output.stderr.is_empty());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        (requests[0].method.as_str(), requests[0].target.as_str()),
        ("POST", IMPORT)
    );
    let body = requests[0].body.as_ref().expect("import body");
    assert_eq!(body["yaml"], yaml);
}

fn export_row(project_id: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "name": "synthetic-projection-probe",
        "project_id": project_id,
        "body": {"group": "synthetic", "event": "session_start", "effect": {"type": "allow"}},
        "description": "project definition",
        "priority": 11,
        "enabled": false,
        "tags": ["fixture"],
        "sources": ["codex"],
    })
}

#[tokio::test]
async fn export_writes_one_yaml_document_with_full_metadata() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    daemon.enqueue(
        "GET",
        EXPORT,
        200,
        serde_json::json!({"view": "export", "rules": [export_row(None)]}),
    );
    let output = program
        .run(daemon.url(), Some(TOKEN), &["rules", "export"])
        .await;
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty());
    let exported: serde_json::Value =
        serde_yaml::from_slice(&output.stdout).expect("parse rule YAML");
    assert_eq!(
        exported,
        serde_json::json!({"rules": {"synthetic-projection-probe": {
            "group": "synthetic", "event": "session_start", "effects": [{"type": "allow"}],
            "description": "project definition", "priority": 11, "enabled": false,
            "tags": ["fixture"], "sources": ["codex"],
        }}})
    );
}

#[tokio::test]
async fn export_refuses_ambiguous_scopes_and_unmarked_list_answers() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let duplicate = serde_json::json!({"view": "export", "rules": [export_row(None), export_row(Some(SESSION))]});
    let legacy =
        serde_json::json!({"success": true, "rules": [{"name": "synthetic-projection-probe"}]});
    daemon.enqueue("GET", EXPORT, 200, duplicate);
    daemon.enqueue("GET", EXPORT, 200, legacy);

    let output = program
        .run(daemon.url(), Some(TOKEN), &["rules", "export"])
        .await;
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(text(&output.stderr), "Error: Multiple scoped rules named 'synthetic-projection-probe'; export an unambiguous selection.\n");

    let output = program
        .run(daemon.url(), Some(TOKEN), &["rules", "export"])
        .await;
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
}

#[tokio::test]
async fn audit_projects_text_and_json_from_the_filtered_rows() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let endpoint = format!("{AUDIT}?session_id={SESSION}&limit=1");
    let entries = serde_json::json!([{
        "id": 7,
        "timestamp": "2026-12-31T08:00:03+00:00",
        "event_type": "session_start",
        "tool_name": null,
        "rule_id": "synthetic-audit-probe",
        "result": "allow",
        "reason": "fixture matched",
    }]);
    for _ in 0..2 {
        daemon.enqueue(
            "GET",
            &endpoint,
            200,
            serde_json::json!({"entries": entries}),
        );
    }

    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["rules", "audit", "-s", SESSION, "-n", "1"],
        )
        .await;
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        "  08:00:03  ALLOW   session_start  None [synthetic-audit-probe] - fixture matched\n"
    );
    assert!(output.stderr.is_empty());

    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["rules", "audit", "-s", SESSION, "-n", "1", "--json"],
        )
        .await;
    assert_exit(&output, 0);
    let rendered: serde_json::Value = serde_json::from_slice(&output.stdout).expect("audit JSON");
    assert_eq!(rendered, entries);
    assert!(output.stderr.is_empty());
}

#[tokio::test]
async fn audit_renders_empty_results_and_reports_daemon_refusals() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let zero = format!("{AUDIT}?limit=0");
    for _ in 0..2 {
        daemon.enqueue("GET", &zero, 200, serde_json::json!({"entries": []}));
    }
    let output = program
        .run(daemon.url(), Some(TOKEN), &["rules", "audit", "-n", "0"])
        .await;
    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout), "No audit entries found.\n");
    assert!(output.stderr.is_empty());
    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["rules", "audit", "-n", "0", "--json"],
        )
        .await;
    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout), "[]\n");
    assert!(output.stderr.is_empty());

    let unsupported = format!("{AUDIT}?limit=50");
    daemon.enqueue(
        "GET",
        &unsupported,
        404,
        serde_json::json!({"detail": "not supported"}),
    );
    let output = program
        .run(daemon.url(), Some(TOKEN), &["rules", "audit", "--json"])
        .await;
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
}
