//! Standalone coverage CLI parity with tests/plans/test_coverage_cli.py.

use std::{fs, path::Path, process::Command};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::{run, OperatorContext};
use crate::command::operator::cli_golden::CliGolden;
use crate::mock_daemon::MockDaemon;

const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
const SNAPSHOT: &str = "/api/mcp/gobby-plans/tools/get_coverage_snapshot";

const PLAN: &str = "> **Plan ID:** plan\n\n\
## A1 Work [category: code]\n\
`kind: deliverable`\n\n\
Implement the covered behavior.\n\n\
**Acceptance:**\n\
- A1.1 - Behavior exists. file: `src/behavior.py`\n\
- A1.2 - Behavior is documented. file: `docs/behavior.md`\n";

fn context(cwd: &Path) -> OperatorContext {
    OperatorContext {
        cwd: cwd.to_owned(),
        gobby_home: cwd.join("home"),
        config_path: None,
        bin_dir: cwd.join("bin"),
        search_path: None,
        session: None,
        daemon_url: Some("http://127.0.0.1:0".into()),
        cargo_target_dir: None,
    }
}

fn authenticated_context(
    cwd: &Path,
    daemon: &MockDaemon,
) -> (OperatorContext, gobby_core::pid_file::PidFileClaim) {
    let mut context = context(cwd);
    context.daemon_url = Some(daemon.url().to_owned());
    fs::create_dir(&context.gobby_home).expect("fixture home");
    let claim = gobby_core::pid_file::claim_pid_file(
        &context.gobby_home.join("gobby.pid"),
        gobby_core::pid_file::Role::Daemon,
    )
    .expect("claim fixture daemon PID file")
    .expect("fixture daemon PID file available");
    fs::write(
        context.gobby_home.join("bootstrap.yaml"),
        "api_key: operator\n",
    )
    .expect("fixture bootstrap");
    (context, claim)
}

fn input_plan(cwd: &Path) -> String {
    fs::write(cwd.join("plan.md"), PLAN).expect("Python plan fixture");
    format!("{:x}", Sha256::digest(PLAN.as_bytes()))
}

fn input_matrix(cwd: &Path, hash: &str, status: &str) {
    let rows: Vec<_> = [
        ("A1.1", "Behavior exists. file: `src/behavior.py`", "src/behavior.py"),
        ("A1.2", "Behavior is documented. file: `docs/behavior.md`", "docs/behavior.md"),
    ]
    .into_iter()
    .map(|(item, prose, artifact)| {
        // Match the Python fixture's sorted JSON with its default separators.
        let node = format!(
            "{{\"artifact_kind\": \"file\", \"artifact_ref\": \"{artifact}\", \"item_id\": \"{item}\", \"prose\": \"{prose}\", \"section_id\": \"A1\"}}"
        );
        json!({"section_id": "A1", "item_id": item,
               "plan_node_hash": format!("{:x}", Sha256::digest(node.as_bytes())), "status": status})
    })
    .collect();
    let matrix = json!({
        "header": {"plan_id": "plan", "root_task_ref": "#1", "project_id": "project", "plan_hash": hash},
        "rows": rows,
    });
    fs::write(cwd.join("matrix.json"), matrix.to_string()).expect("Python matrix fixture");
}

fn arguments(cwd: &Path, plan_id: &str, hash: &str, source: &str) -> Vec<String> {
    let plan = cwd.join("plan.md");
    [
        "plan",
        "coverage",
        "--plan",
        plan.to_str().expect("plan path"),
        "--plan-id",
        plan_id,
        "--plan-hash",
        hash,
        "--task-tree",
        source,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn matrix_arguments(cwd: &Path, plan_id: &str, hash: &str) -> Vec<String> {
    let mut args = arguments(cwd, plan_id, hash, "matrix-file");
    args.extend([
        "--matrix-file".into(),
        cwd.join("matrix.json").display().to_string(),
    ]);
    args
}

#[tokio::test]
async fn standalone_coverage_replays_help_and_usage() {
    let root = TempDir::new().expect("fixture directory");
    let context = context(root.path());
    for name in [
        "cli_v2_plan_help",
        "cli_v2_plan_unknown_subcommand",
        "cli_v2_plan_coverage_help",
        "cli_v2_plan_coverage_missing_options",
    ] {
        let golden = CliGolden::load(name).expect("recorded CLI case");
        let output = run(&golden.invocation.argv, &context).await;
        golden.assert_output(output.exit, &output.stdout, &output.stderr);
        assert!(!root.path().join(".gobby").exists());
    }
}

#[tokio::test]
async fn standalone_matrix_preserves_statuses_and_manifest_offline() {
    for (status, exit) in [
        ("covered", 0),
        ("deferred", 0),
        ("missing", 2),
        ("invalid", 3),
    ] {
        let root = TempDir::new().expect("fixture directory");
        let cwd = root.path();
        let hash = input_plan(cwd);
        input_matrix(cwd, &hash, status);
        let manifest = cwd.join("out.coverage.yaml");
        let mut args = matrix_arguments(cwd, "plan", &hash);
        args.extend(["--manifest".into(), manifest.display().to_string()]);
        let output = run(&args, &context(cwd)).await;
        assert_eq!(output.exit, exit, "{status}: {}", output.stderr);
        assert_eq!(output.stdout, format!("{}\n", manifest.display()));
        let body: Value = serde_yaml::from_str(&fs::read_to_string(manifest).expect("manifest"))
            .expect("coverage YAML");
        assert_eq!(body["header"]["plan_hash"], hash);
        assert_eq!(body["header"]["root_task_ref"], "#1");
        assert_eq!(body["rows"].as_array().expect("matrix rows").len(), 2);
        for row in body["rows"].as_array().expect("matrix rows") {
            assert_eq!(row["status"], status);
        }
    }
}

#[tokio::test]
async fn standalone_matrix_refuses_stale_hash_and_db_scope() {
    let root = TempDir::new().expect("fixture directory");
    let cwd = root.path();
    let hash = input_plan(cwd);
    input_matrix(cwd, &"0".repeat(64), "covered");
    let mut args = matrix_arguments(cwd, "plan", &hash);
    let output = run(&args, &context(cwd)).await;
    assert_eq!(output.exit, 4, "{}", output.stderr);
    args.extend(["--project-id".into(), "project".into()]);
    let output = run(&args, &context(cwd)).await;
    assert_eq!(output.exit, 6, "{}", output.stderr);
    assert!(!cwd.join(".gobby").exists());
}

#[tokio::test]
async fn standalone_matrix_reports_manifest_identity_errors() {
    let root = TempDir::new().expect("fixture directory");
    let cwd = root.path();
    let hash = input_plan(cwd);
    input_matrix(cwd, &hash, "covered");
    let output = run(&matrix_arguments(cwd, "///", &hash), &context(cwd)).await;
    assert_eq!(output.exit, 7, "{}", output.stderr);
    let manifest = cwd.join("existing.coverage.yaml");
    let mut args = matrix_arguments(cwd, "plan", &hash);
    args.extend(["--manifest".into(), manifest.display().to_string()]);
    for (plan_id, exit) in [("plan", 5), ("other", 8)] {
        let existing = format!(
            "header:\n  plan_id: {plan_id}\n  plan_hash: old\n  root_task_ref: '#1'\n  project_id: project\nrows: []\n"
        );
        fs::write(&manifest, &existing).expect("existing manifest");
        let output = run(&args, &context(cwd)).await;
        assert_eq!(output.exit, exit, "{}", output.stderr);
        assert_eq!(
            fs::read_to_string(&manifest).expect("existing manifest"),
            existing
        );
    }
}

#[tokio::test]
async fn standalone_matrix_task_evidence_matches_local_python_outcomes() {
    let root = TempDir::new().expect("fixture directory");
    let cwd = root.path();
    let hash = input_plan(cwd);
    input_matrix(cwd, &hash, "covered");
    let manifest = cwd.join("evidence.coverage.yaml");
    let mut args = matrix_arguments(cwd, "plan", &hash);
    args.extend(["--manifest".into(), manifest.display().to_string()]);
    args.extend(["--evidence".into(), "task-diff:#1".into()]);
    let output = run(&args, &context(cwd)).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    let before = fs::read_to_string(&manifest).expect("evidence manifest");
    let body: Value = serde_yaml::from_str(&before).expect("coverage YAML");
    let diagnostic = "Evidence spec requires --project-id for #1";
    assert_eq!(
        body["header"]["evidence"],
        json!([{"kind":"task-diff","ref":"#1","status":"invalid",
                "detail":diagnostic,"artifacts_touched":[]}]),
    );

    *args.last_mut().expect("evidence value") = "worktree-diff:#1".into();
    let output = run(&args, &context(cwd)).await;
    assert_eq!(output.exit, 3, "{}", output.stderr);
    assert_eq!(output.stderr, format!("Error: {diagnostic}\n"));
    assert_eq!(
        fs::read_to_string(&manifest).expect("unchanged manifest"),
        before
    );

    *args.last_mut().expect("evidence value") = "bogus".into();
    args.extend(["--project-id".into(), PROJECT.into()]);
    let output = run(&args, &context(cwd)).await;
    assert_eq!(output.exit, 3, "{}", output.stderr);
    assert_eq!(output.stderr, "Error: Invalid evidence spec: bogus\n");
    assert_eq!(
        fs::read_to_string(&manifest).expect("unchanged manifest"),
        before
    );
}

#[tokio::test]
async fn standalone_db_unreachable_daemon_writes_no_manifest() {
    let root = TempDir::new().expect("fixture directory");
    let cwd = root.path();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("allocate fixture port");
    let address = listener.local_addr().expect("fixture address");
    drop(listener);
    let mut context = context(cwd);
    context.daemon_url = Some(format!("http://{address}"));
    let hash = input_plan(cwd);
    let mut args = arguments(cwd, "plan", &hash, "db");
    args.extend([
        "--root-task".into(),
        "#1".into(),
        "--project-id".into(),
        PROJECT.into(),
    ]);
    let output = run(&args, &context).await;
    assert_eq!(output.exit, 3, "{}", output.stderr);
    assert_eq!(output.stderr, "Error: daemon request failed\n");
    assert!(!cwd.join(".gobby").exists());
}

#[tokio::test]
async fn standalone_db_replays_recorded_checkout_and_writes_manifest() {
    let root = TempDir::new().expect("fixture directory");
    let cwd = root.path();
    fs::write(cwd.join("README.md"), "# E2E Test Project\n").expect("recorded checkout readme");
    let daemon = MockDaemon::start("operator").await;
    let (context, _claim) = authenticated_context(cwd, &daemon);
    // cli_v2_tasks.sql, projected to coverage fields.
    let tasks = json!([
        {"reference":"#1","path":"1","state":"open","labels":[],"criteria":"","dependencies":[]},
        {"reference":"#2","path":"1.2","parent":"#1","state":"blocked","labels":["synthetic-label"],"criteria":"","dependencies":["#3"]},
        {"reference":"#3","path":"3","state":"open","labels":[],"criteria":"","dependencies":[]},
        {"reference":"#4","path":"4","state":"closed","labels":[],"criteria":"","dependencies":[],"close_reason":"completed"},
        {"reference":"#5","path":"5","state":"escalated","labels":[],"criteria":"","dependencies":[]},
        {"reference":"#6","path":"6","state":"open","labels":[],"criteria":"","dependencies":[]},
    ]);
    daemon.enqueue(
        "POST",
        SNAPSHOT,
        200,
        json!({"success": true, "result": {"tasks": tasks}}),
    );
    let golden = CliGolden::load("cli_v2_plan_coverage_db_tree").expect("recorded db case");
    let root_text = cwd.to_str().expect("fixture path");
    let args: Vec<_> = golden
        .invocation
        .argv
        .iter()
        .map(|arg| arg.replace("@root:cwd@", root_text))
        .collect();
    let output = run(&args, &context).await;
    golden.assert_output(
        output.exit,
        &output.stdout.replace(root_text, "@root:cwd@"),
        &output.stderr,
    );
    let body: Value = serde_yaml::from_str(
        &fs::read_to_string(cwd.join("cli-v2-coverage.yaml")).expect("recorded manifest path"),
    )
    .expect("coverage YAML");
    assert_eq!(body["header"]["project_id"], PROJECT);
    assert_eq!(body["header"]["root_task_ref"], "#1");
    assert_eq!(body["header"]["task_tree_source"], "db");
    assert_eq!(body["rows"], json!([]));
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, SNAPSHOT);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer operator")
    );
    assert_eq!(
        requests[0].body.as_ref(),
        Some(&json!({"project_id": PROJECT}))
    );
}

fn fixture_git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "user.name=Coverage Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .expect("run fixture git");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("fixture Git stdout")
}

#[tokio::test]
async fn standalone_db_resolves_task_diff_from_local_commit() {
    let root = TempDir::new().expect("fixture directory");
    let cwd = root.path();
    let hash = input_plan(cwd);
    fixture_git(cwd, &["init", "--quiet"]);
    fs::create_dir(cwd.join("src")).expect("fixture source directory");
    fs::write(cwd.join("src/behavior.py"), "value = 1\n").expect("synthetic change");
    fixture_git(cwd, &["add", "--", "src/behavior.py"]);
    fixture_git(cwd, &["commit", "--quiet", "-m", "Synthetic evidence"]);
    let sha = fixture_git(cwd, &["rev-parse", "HEAD"]);

    let daemon = MockDaemon::start("operator").await;
    let (context, _claim) = authenticated_context(cwd, &daemon);
    daemon.enqueue(
        "POST",
        SNAPSHOT,
        200,
        json!({"success": true, "result": {"tasks": [], "evidence": {"commits": [sha.trim()]}}}),
    );
    let manifest = cwd.join("task-evidence.coverage.yaml");
    let mut args = arguments(cwd, "plan", &hash, "db");
    args.extend([
        "--root-task".into(),
        "#1".into(),
        "--project-id".into(),
        PROJECT.into(),
        "--evidence".into(),
        "task-diff:#1".into(),
        "--manifest".into(),
        manifest.display().to_string(),
    ]);
    let output = run(&args, &context).await;
    assert_eq!(output.exit, 2, "{}", output.stderr);
    assert_eq!(output.stdout, format!("{}\n", manifest.display()));
    let body: Value = serde_yaml::from_str(&fs::read_to_string(manifest).expect("manifest"))
        .expect("coverage YAML");
    assert_eq!(
        body["header"]["evidence"],
        json!([{"kind":"task-diff","ref":"#1","status":"resolved", "detail":"task diff for #1",
                "artifacts_touched":["src/behavior.py"]}]),
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, SNAPSHOT);
    assert_eq!(
        requests[0].body.as_ref(),
        Some(&json!({"project_id": PROJECT, "evidence": {"kind": "task-diff", "task_ref": "#1"}})),
    );
}

#[tokio::test]
async fn standalone_worktree_diff_unknown_task_exits_without_a_manifest() {
    let root = TempDir::new().expect("fixture directory");
    let cwd = root.path();
    let hash = input_plan(cwd);
    let daemon = MockDaemon::start("operator").await;
    let (context, _claim) = authenticated_context(cwd, &daemon);
    daemon.enqueue(
        "POST",
        SNAPSHOT,
        200,
        json!({"success": true, "result": {"tasks": [], "evidence": {"error": "Task not found: #9"}}}),
    );
    let manifest = cwd.join("worktree-evidence.coverage.yaml");
    let mut args = arguments(cwd, "plan", &hash, "db");
    args.extend([
        "--root-task".into(),
        "#1".into(),
        "--project-id".into(),
        PROJECT.into(),
        "--evidence".into(),
        "worktree-diff:#9".into(),
        "--manifest".into(),
        manifest.display().to_string(),
    ]);
    let output = run(&args, &context).await;
    assert_eq!(output.exit, 3, "{}", output.stderr);
    assert!(output.stderr.contains("Task not found: #9"));
    assert!(output.stdout.is_empty());
    assert!(!manifest.exists());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, SNAPSHOT);
    assert_eq!(
        requests[0].body.as_ref(),
        Some(
            &json!({"project_id": PROJECT, "evidence": {"kind": "worktree-diff", "task_ref": "#9"}})
        ),
    );
}

#[tokio::test]
async fn standalone_task_diff_without_commits_records_invalid_evidence() {
    let root = TempDir::new().expect("fixture directory");
    let cwd = root.path();
    let hash = input_plan(cwd);
    let daemon = MockDaemon::start("operator").await;
    let (context, _claim) = authenticated_context(cwd, &daemon);
    daemon.enqueue(
        "POST",
        SNAPSHOT,
        200,
        json!({"success": true, "result": {"tasks": [], "evidence": {"commits": []}}}),
    );
    let manifest = cwd.join("empty-task-diff.coverage.yaml");
    let mut args = arguments(cwd, "plan", &hash, "db");
    args.extend([
        "--root-task".into(),
        "#1".into(),
        "--project-id".into(),
        PROJECT.into(),
        "--evidence".into(),
        "task-diff:#1".into(),
        "--manifest".into(),
        manifest.display().to_string(),
    ]);
    let output = run(&args, &context).await;
    assert_eq!(output.exit, 2, "{}", output.stderr);
    let body: Value = serde_yaml::from_str(&fs::read_to_string(manifest).expect("manifest"))
        .expect("coverage YAML");
    assert_eq!(
        body["header"]["evidence"],
        json!([{
            "kind": "task-diff", "ref": "#1", "status": "invalid",
            "detail": "task diff for #1 is empty; link at least one commit to the task",
            "artifacts_touched": [],
        }])
    );
}

#[tokio::test]
async fn standalone_matrix_normalizes_scalar_ids_and_embedded_evidence() {
    let root = TempDir::new().expect("fixture directory");
    let cwd = root.path();
    let plan = PLAN.replace("A1", "1.1");
    fs::write(cwd.join("plan.md"), &plan).expect("plan");
    let hash = format!("{:x}", Sha256::digest(plan.as_bytes()));
    let node = r#"{"artifact_kind": "file", "artifact_ref": "src/behavior.py", "item_id": "1.1.1", "prose": "Behavior exists. file: `src/behavior.py`", "section_id": "1.1"}"#;
    let node = format!("{:x}", Sha256::digest(node.as_bytes()));
    fs::write(cwd.join("matrix.json"), format!(
        "header:\n  plan_hash: {hash}\n  project_id: project\n  root_task_ref: '#1'\nrows:\n  - section_id: 1.1\n    item_id: 1.1.1\n    plan_node_hash: {node}\n    status: covered\n    leaves:\n      - leaf_task_ref: 3\n        validation_criteria_snippet: 10\n        matched_artifact_ref: 100\n"
    )).expect("coverage matrix");
    let evidence = cwd.join("evidence.yaml");
    let manifest = cwd.join("matrix-evidence.coverage.yaml");
    let mut args = matrix_arguments(cwd, "plan", &hash);
    args.extend([
        "--evidence".into(),
        "coverage-matrix:evidence.yaml".into(),
        "--manifest".into(),
        manifest.display().to_string(),
    ]);
    for (yaml, expected) in [
        (
            "header:\n  evidence:\n    - kind: commits\n      status: unknown\n      reason: Missing history\n      artifacts_touched: []\n",
            json!({"kind": "commits", "ref": "evidence.yaml#header-evidence-1", "status": "invalid", "detail": "Missing history", "artifacts_touched": []}),
        ),
        (
            "- section_id: 1.1\n  item_id: 1.1.1\n  leaves:\n    - matched_artifact_ref: 100\n  evidence:\n    - kind: unrecognized\n      artifacts_touched: []\n",
            json!({"kind": "coverage-matrix", "ref": "1.1:1.1.1", "status": "resolved", "detail": "coverage evidence", "artifacts_touched": []}),
        ),
    ] {
        fs::write(&evidence, yaml).expect("evidence fixture");
        let output = run(&args, &context(cwd)).await;
        assert_eq!(output.exit, 2, "{}", output.stderr);
        let body: Value = serde_yaml::from_str(&fs::read_to_string(&manifest).expect("manifest"))
            .expect("coverage YAML");
        assert_eq!(body["rows"][0]["status"], "covered");
        assert_eq!(body["rows"][0]["leaves"][0], json!({
            "leaf_task_ref": "3", "validation_criteria_snippet": "10", "matched_artifact_ref": "100",
        }));
        assert_eq!(body["header"]["evidence"], json!([expected]));
    }
    fs::write(&evidence, "header:\n  evidence: [42]\n").expect("malformed header evidence");
    let output = run(&args, &context(cwd)).await;
    assert_eq!(output.exit, 3);
    assert!(output
        .stderr
        .contains("header evidence 1 must be a mapping"));
}

#[tokio::test]
async fn standalone_coverage_validates_empty_arguments_and_limits_alias_checks() {
    let root = TempDir::new().expect("fixture directory");
    fs::create_dir_all(root.path().join("Parent")).expect("existing parent spelling");
    let cwd = root.path().join("parent").join("checkout");
    fs::create_dir_all(&cwd).expect("checkout directory");
    let hash = input_plan(&cwd);
    input_matrix(&cwd, &hash, "covered");
    let context = context(&cwd);

    let mut args = matrix_arguments(&cwd, "plan", &hash);
    args.extend(["--evidence".into(), String::new()]);
    let output = run(&args, &context).await;
    assert_eq!(output.exit, 3, "{}", output.stderr);
    assert!(output.stderr.contains("Invalid evidence spec"));
    for (task, project) in [("", PROJECT), ("#1", "")] {
        let mut args = arguments(&cwd, "plan", &hash, "db");
        args.extend([
            "--root-task".into(),
            task.into(),
            "--project-id".into(),
            project.into(),
        ]);
        let output = run(&args, &context).await;
        assert_eq!(output.exit, 6, "{}", output.stderr);
    }

    let output = run(&matrix_arguments(&cwd, "plan", &hash), &context).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert!(Path::new(output.stdout.trim_end()).is_file());
}
