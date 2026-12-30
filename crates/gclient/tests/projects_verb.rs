use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;

use super::cli_golden::CliGolden;
use super::{projects, OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

#[path = "projects_refresh_verb.rs"]
mod refresh;
#[path = "projects_repair_verb.rs"]
mod repair;

const PROJECT: &str = "c5b00000-0000-4000-8000-000000000001";
const CREATED: &str = "2026-01-01T00:00:00+00:00";
const ROOT: &str = "/synthetic/checkout";
const MACHINE: &str = "21000000-0000-4000-8000-000000000002";
const OTHER: &str = "c5b00000-0000-4000-8000-000000000002";
/// The working directory and Gobby home of a verb that reads neither.
const UNUSED: &str = "/synthetic/unused";

/// A row as the native list serves it, with the fields the CLI does not print.
fn row(id: &str, name: &str, root: Option<&str>) -> Value {
    json!({
        "id": id, "name": name, "display_name": name,
        "created_at": CREATED, "updated_at": CREATED,
        "session_count": 1, "open_task_count": 2, "last_activity_at": null,
        "checkout": root.map(|root| json!({"machine_id": "synthetic-machine", "root_path": root})),
        "approval_rules": [], "validation_detection": null
    })
}

/// Run `arguments` against a daemon that serves `rows`, or that must not be asked when `None`.
async fn run(arguments: &[String], rows: Option<Value>) -> OperatorOutput {
    let daemon = MockDaemon::start("operator").await;
    let expected = usize::from(rows.is_some());
    if let Some(rows) = rows {
        daemon.enqueue("GET", "/api/projects", 200, rows);
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = projects::run(arguments, Path::new(UNUSED), Path::new(UNUSED), &client).await;
    let requests = daemon.requests();
    assert_eq!(requests.len(), expected, "requests sent");
    for request in requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, "/api/projects");
        assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
    }
    output
}

async fn run_words(arguments: &[&str], rows: Value) -> OperatorOutput {
    let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
    run(&arguments, Some(rows)).await
}

async fn replay(case_name: &str, rows: Option<Value>) {
    let golden = CliGolden::load(case_name).expect("recorded projects case");
    let (group, arguments) = golden
        .invocation
        .argv
        .split_first()
        .expect("group and arguments");
    assert_eq!(group, "projects");
    let output = run(arguments, rows).await;
    golden.assert_output(
        output.exit,
        &output
            .stdout
            .replace(ROOT, "@root:cwd@")
            .replace(PROJECT, "@uuid:1@")
            .replace(CREATED, "@ts:1@"),
        &output.stderr,
    );
}

#[tokio::test]
async fn usage_cases_match_recorded_cli_without_a_request() {
    for case_name in [
        "cli_v5b_projects_help",
        "cli_v5b_projects_unknown_subcommand",
        "cli_v5b_projects_list_unknown_option",
    ] {
        replay(case_name, None).await;
    }
}

#[tokio::test]
async fn list_matches_recorded_cli_and_hides_system_projects() {
    let mut rows: Vec<Value> = [
        "cli-v5b-delete",
        "cli-v5b-other",
        "cli-v5b-plan-project",
        "cli-v5b-project",
        "cli-v5b-purge",
        "cli-v5b-rename",
        "cli-v5b-source",
    ]
    .into_iter()
    .map(|name| {
        let id = if name == "cli-v5b-plan-project" {
            "5a4db0c5-0000-4000-8000-000000000001"
        } else {
            PROJECT
        };
        row(id, name, None)
    })
    .collect();
    rows.push(row(
        "00000000-0000-4000-8000-000000000001",
        "E2E Test Project",
        Some(ROOT),
    ));
    rows.push(row(PROJECT, "_personal", None));
    replay("cli_v5b_projects_list", Some(Value::Array(rows))).await;
}

#[tokio::test]
async fn list_all_includes_system_projects() {
    let rows = json!([row(PROJECT, "_personal", None)]);
    let output = run_words(&["list", "--all"], rows).await;
    assert_eq!(output.exit, 0);
    assert_eq!(
        output.stdout,
        "Found 1 project(s):\n\n  _personal            c5b00000-000\n"
    );
}

#[tokio::test]
async fn list_without_visible_projects_prints_the_registration_hint() {
    let rows = json!([row(PROJECT, "_personal", None)]);
    let output = run_words(&["list"], rows).await;
    assert_eq!(output.exit, 0);
    assert_eq!(
        output.stdout,
        "No projects found.\nUse 'gobby init' in a project directory to register it.\n"
    );
}

#[tokio::test]
async fn show_matches_recorded_cli() {
    let rows = json!([row(PROJECT, "cli-v5b-project", None)]);
    replay("cli_v5b_projects_show", Some(rows.clone())).await;
    replay("cli_v5b_projects_show_unknown", Some(rows)).await;
}

#[tokio::test]
async fn show_prefers_an_id_over_a_project_named_like_it() {
    let rows = json!([
        row("c5b00000-0000-4000-8000-000000000002", PROJECT, None),
        row(PROJECT, "synthetic-project", Some(ROOT)),
    ]);
    let output = run_words(&["show", PROJECT], rows).await;
    assert_eq!(output.exit, 0);
    assert_eq!(
        output.stdout,
        format!(
            "Project: synthetic-project\n  ID: {PROJECT}\n  Checkout: {ROOT}\n  \
             Created: {CREATED}\n  Updated: {CREATED}\n"
        )
    );
}

#[tokio::test]
async fn json_output_keeps_only_the_recorded_cli_keys() {
    let rows = json!([row(PROJECT, "synthetic-project", Some(ROOT))]);
    let expected = json!({
        "id": PROJECT, "name": "synthetic-project",
        "created_at": CREATED, "updated_at": CREATED,
        "checkout": {"machine_id": "synthetic-machine", "root_path": ROOT}
    });
    let list = run_words(&["list", "--json"], rows.clone()).await;
    assert_eq!(list.exit, 0);
    assert_eq!(
        serde_json::from_str::<Value>(&list.stdout).expect("list JSON"),
        json!([expected])
    );
    let show = run_words(&["show", "synthetic-project", "--json"], rows).await;
    assert_eq!(show.exit, 0);
    assert_eq!(
        serde_json::from_str::<Value>(&show.stdout).expect("show JSON"),
        expected
    );
}

/// The write a verb must send for `PROJECT` after its read, and the daemon's answer.
struct Write {
    method: &'static str,
    body: Option<Value>,
    status: u16,
    reply: Value,
}

/// Run a write verb against two projects: `name` under `PROJECT`, and `cli-v5b-other`.
async fn run_write(arguments: &[String], name: &str, write: Option<Write>) -> OperatorOutput {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        "/api/projects",
        200,
        json!([
            row(
                "c5b00000-0000-4000-8000-000000000002",
                "cli-v5b-other",
                None
            ),
            row(PROJECT, name, None),
        ]),
    );
    let target = format!("/api/projects/{PROJECT}");
    if let Some(write) = &write {
        daemon.enqueue(write.method, &target, write.status, write.reply.clone());
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = projects::run(arguments, Path::new(UNUSED), Path::new(UNUSED), &client).await;
    let requests = daemon.requests();
    assert_eq!(
        requests.len(),
        1 + usize::from(write.is_some()),
        "requests sent"
    );
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/api/projects");
    if let Some(write) = write {
        assert_eq!(requests[1].method, write.method);
        assert_eq!(requests[1].target, target);
        assert_eq!(
            requests[1].authorization.as_deref(),
            Some("Bearer operator")
        );
        assert_eq!(requests[1].body, write.body);
    }
    output
}

async fn replay_write(case_name: &str, name: &str, write: Option<Write>) {
    let golden = CliGolden::load(case_name).expect("recorded projects case");
    let output = run_write(&golden.invocation.argv[1..], name, write).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

fn words(arguments: &[&str]) -> Vec<String> {
    arguments.iter().map(ToString::to_string).collect()
}

fn deletion(status: u16, reply: Value) -> Option<Write> {
    Some(Write {
        method: "DELETE",
        body: None,
        status,
        reply,
    })
}

#[tokio::test]
async fn rename_matches_recorded_cli() {
    let write = Write {
        method: "PATCH",
        body: Some(json!({"name": "cli-v5b-renamed"})),
        status: 200,
        reply: row(PROJECT, "cli-v5b-renamed", None),
    };
    replay_write("cli_v5b_projects_rename", "cli-v5b-rename", Some(write)).await;
}

#[tokio::test]
async fn delete_matches_recorded_cli() {
    let reply = json!({"status": "deleted", "id": PROJECT});
    replay_write(
        "cli_v5b_projects_delete",
        "cli-v5b-delete",
        deletion(200, reply.clone()),
    )
    .await;
    let joined = words(&["delete", PROJECT, "--confirm=synthetic-project"]);
    let output = run_write(&joined, "synthetic-project", deletion(200, reply)).await;
    assert_eq!(output.exit, 0);
    assert_eq!(output.stdout, "Deleted project: synthetic-project\n");
}

#[tokio::test]
async fn refused_writes_match_recorded_cli_without_a_write() {
    for case_name in [
        "cli_v5b_projects_rename_taken_name",
        "cli_v5b_projects_delete_confirmation_mismatch",
    ] {
        replay_write(case_name, "cli-v5b-project", None).await;
    }
}

#[tokio::test]
async fn protected_reserved_and_unknown_projects_send_no_write() {
    for (arguments, name, stderr) in [
        (
            &["rename", "gobby", "synthetic-project"][..],
            "gobby",
            "Cannot rename protected project: gobby\n",
        ),
        (
            &["rename", "synthetic-project", "_global"],
            "synthetic-project",
            "Cannot use reserved name: _global\n",
        ),
        (
            &["delete", "_personal", "--confirm", "_personal"],
            "_personal",
            "Cannot delete protected project: _personal\n",
        ),
        (
            &["delete", "absent", "--confirm", "absent"],
            "synthetic-project",
            "Project not found: absent\n",
        ),
    ] {
        let output = run_write(&words(arguments), name, None).await;
        assert_eq!(output.exit, 1, "{arguments:?}");
        assert_eq!(output.stdout, "", "{arguments:?}");
        assert_eq!(output.stderr, stderr, "{arguments:?}");
    }
}

#[tokio::test]
async fn a_refused_delete_reports_the_daemon_and_no_success() {
    let refusal = json!({"detail": "synthetic refusal"});
    let arguments = words(&["delete", PROJECT, "--confirm", "synthetic-project"]);
    let output = run_write(&arguments, "synthetic-project", deletion(403, refusal)).await;
    assert_eq!(output.exit, 1);
    assert_eq!(output.stdout, "");
    assert!(output.stderr.contains("synthetic refusal"));
}

#[tokio::test]
async fn write_usage_errors_match_python_without_a_request() {
    const RENAME: &str = "Usage: gobby projects rename [OPTIONS] PROJECT_REF NEW_NAME\n\
                          Try 'gobby projects rename --help' for help.\n\n";
    const DELETE: &str = "Usage: gobby projects delete [OPTIONS] PROJECT_REF\n\
                          Try 'gobby projects delete --help' for help.\n\n";
    for (arguments, usage, message) in [
        (&["rename"][..], RENAME, "Missing argument 'PROJECT_REF'."),
        (&["rename", "a"], RENAME, "Missing argument 'NEW_NAME'."),
        (
            &["rename", "a", "b", "c"],
            RENAME,
            "Got unexpected extra argument (c)",
        ),
        (&["delete"], DELETE, "Missing argument 'PROJECT_REF'."),
        (&["delete", "a"], DELETE, "Missing option '--confirm'."),
        (
            &["delete", "a", "--confirm"],
            "",
            "Option '--confirm' requires an argument.",
        ),
        (
            &["list", "--json=1"],
            "",
            "Option '--json' does not take a value.",
        ),
    ] {
        assert_usage_error(arguments, usage, message).await;
    }
}

async fn assert_usage_error(arguments: &[&str], usage: &str, message: &str) {
    let output = run(&words(arguments), None).await;
    assert_eq!(output.exit, 2, "{arguments:?}");
    assert_eq!(output.stdout, "", "{arguments:?}");
    assert_eq!(
        output.stderr,
        format!("{usage}Error: {message}\n"),
        "{arguments:?}"
    );
}

/// A checkout marked as `PROJECT`, and the Gobby home of this machine.
struct Place {
    cwd: TempDir,
    home: TempDir,
}

impl Place {
    fn new() -> Self {
        let cwd = tempfile::tempdir().expect("isolated checkout");
        let dot = cwd.path().join(".gobby");
        std::fs::create_dir(&dot).expect("project marker directory");
        std::fs::write(dot.join("project.json"), json!({"id": PROJECT}).to_string())
            .expect("project marker");
        let home = tempfile::tempdir().expect("isolated Gobby home");
        std::fs::write(home.path().join("machine_id"), MACHINE).expect("machine ID");
        Self { cwd, home }
    }

    fn root(&self) -> &str {
        self.cwd.path().to_str().expect("UTF-8 checkout")
    }
}

fn deleted_row(id: &str, name: &str) -> Value {
    let mut row = row(id, name, None);
    row["deleted_at"] = json!(CREATED);
    row
}

fn post(body: Option<Value>, status: u16, reply: Value) -> Option<Write> {
    Some(Write {
        method: "POST",
        body,
        status,
        reply,
    })
}

/// Run purge or rebind against `rows`, expecting `write` at that verb's route for `PROJECT`.
async fn run_retained(
    arguments: &[String],
    place: &Place,
    rows: Value,
    write: Option<Write>,
) -> OperatorOutput {
    let target = match arguments[0].as_str() {
        "purge" => format!("/api/projects/{PROJECT}/purge"),
        _ => format!("/api/projects/{PROJECT}/checkouts/{MACHINE}/rebind"),
    };
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", "/api/projects?include_deleted=true", 200, rows);
    if let Some(write) = &write {
        daemon.enqueue(write.method, &target, write.status, write.reply.clone());
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = projects::run(arguments, place.cwd.path(), place.home.path(), &client).await;
    let requests = daemon.requests();
    assert_eq!(
        requests.len(),
        1 + usize::from(write.is_some()),
        "requests sent by {arguments:?}"
    );
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/api/projects?include_deleted=true");
    if let Some(write) = write {
        assert_eq!(requests[1].method, write.method);
        assert_eq!(requests[1].target, target);
        assert_eq!(
            requests[1].authorization.as_deref(),
            Some("Bearer operator")
        );
        assert_eq!(requests[1].body, write.body);
    }
    output
}

fn assert_refused(output: &OperatorOutput, stderr: &str) {
    assert_eq!(output.exit, 1, "{stderr}");
    assert_eq!(output.stdout, "", "{stderr}");
    assert_eq!(output.stderr, stderr);
}

fn rebound(root: &str) -> Value {
    json!({"checkout": {"machine_id": MACHINE, "root_path": root}})
}

#[tokio::test]
async fn purge_matches_recorded_cli_for_a_deleted_project() {
    let golden = CliGolden::load("cli_v5b_projects_purge").expect("recorded purge case");
    let reply = json!({
        "project_id": PROJECT, "status": "purged", "message": "Project purge completed"
    });
    let output = run_retained(
        &golden.invocation.argv[1..],
        &Place::new(),
        json!([deleted_row(PROJECT, "cli-v5b-purge")]),
        post(None, 200, reply),
    )
    .await;
    golden.assert_output(
        output.exit,
        &output.stdout.replace(PROJECT, "@uuid:1@"),
        &output.stderr,
    );
}

#[tokio::test]
async fn purge_and_rebind_refusals_match_recorded_cli_without_a_write() {
    for case_name in [
        "cli_v5b_projects_purge_confirmation_mismatch",
        "cli_v5b_projects_rebind_unknown_project",
    ] {
        let golden = CliGolden::load(case_name).expect("recorded projects case");
        let output = run_retained(
            &golden.invocation.argv[1..],
            &Place::new(),
            json!([row(PROJECT, "cli-v5b-project", None)]),
            None,
        )
        .await;
        golden.assert_output(output.exit, &output.stdout, &output.stderr);
    }
}

#[tokio::test]
async fn a_refused_purge_reports_the_daemon_and_no_success() {
    let protected = json!({"detail": {
        "project_id": PROJECT, "status": "protected", "message": "Project 'gobby' is protected"
    }});
    // A 502 or 503 can quote backend output, so its text is never shown, whatever its shape.
    let unavailable = json!({"detail": "synthetic backend text"});
    let gateway = json!({"error": "synthetic backend text", "backend": {}});
    let oversized = json!({"detail": "x".repeat(16 * 1024)});
    for (status, reply, stderr) in [
        (
            403,
            protected,
            "Purge failed: Project 'gobby' is protected\n",
        ),
        (
            503,
            unavailable,
            "Purge failed: daemon backend unavailable (HTTP 503)\n",
        ),
        (
            502,
            gateway,
            "Purge failed: daemon backend unavailable (HTTP 502)\n",
        ),
        (
            500,
            oversized,
            "Purge failed: daemon returned non-JSON HTTP 500\n",
        ),
    ] {
        let output = run_retained(
            &words(&["purge", PROJECT, "--confirm", "gobby"]),
            &Place::new(),
            json!([row(PROJECT, "gobby", None)]),
            post(None, status, reply),
        )
        .await;
        assert_refused(&output, stderr);
    }
}

/// Purge `PROJECT` against a daemon that answers the purge only after `elapsed`.
async fn purge_answered_after(elapsed: Duration) -> OperatorOutput {
    let target = format!("/api/projects/{PROJECT}/purge");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        "/api/projects?include_deleted=true",
        200,
        json!([deleted_row(PROJECT, "synthetic-project")]),
    );
    let release = daemon.enqueue_held("POST", &target, 200, json!({"status": "purged"}));
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let place = Place::new();
    let arguments = words(&["purge", PROJECT, "--confirm", "synthetic-project"]);
    let answer = async {
        tokio::time::timeout(
            Duration::from_secs(5),
            daemon.wait_for_request(|request| request.method == "POST" && request.target == target),
        )
        .await
        .expect("held purge request reached the mock daemon");
        // Only the purge is in flight, so only its deadline sees the time pass.
        tokio::time::pause();
        tokio::time::advance(elapsed).await;
        tokio::time::resume();
        release.notify_one();
    };
    let purge = projects::run(&arguments, place.cwd.path(), place.home.path(), &client);
    let (output, ()) = tokio::join!(purge, answer);
    output
}

/// `purge_project` in `src/gobby/cli/projects.py` calls the daemon with `timeout=300.0`.
#[tokio::test]
async fn purge_waits_as_long_as_python_for_the_daemon() {
    let output = purge_answered_after(Duration::from_secs(290)).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(output.stdout, "{\n  \"status\": \"purged\"\n}\n");
}

#[tokio::test]
async fn purge_gives_up_after_the_python_deadline() {
    let output = purge_answered_after(Duration::from_secs(301)).await;
    assert_eq!(output.exit, 3, "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("daemon request timed out"),
        "{}",
        output.stderr
    );
}

#[tokio::test]
async fn purge_refuses_a_name_that_several_projects_have_held() {
    for other in [deleted_row(OTHER, "twin"), row(OTHER, "twin", None)] {
        let output = run_retained(
            &words(&["purge", "twin", "--confirm", "twin"]),
            &Place::new(),
            json!([deleted_row(PROJECT, "twin"), other]),
            None,
        )
        .await;
        assert_refused(&output, "ambiguous project name 'twin'; use a UUID\n");
    }
}

#[tokio::test]
async fn rebind_matches_recorded_cli() {
    let golden = CliGolden::load("cli_v5b_projects_rebind").expect("recorded rebind case");
    let place = Place::new();
    let output = run_retained(
        &golden.invocation.argv[1..],
        &place,
        json!([row(PROJECT, "cli-v5b-plan-project", None)]),
        post(Some(json!({"root_path": place.root()})), 200, rebound(ROOT)),
    )
    .await;
    golden.assert_output(
        output.exit,
        &output
            .stdout
            .replace(ROOT, "@root:cwd@")
            .replace(PROJECT, "@uuid:1@"),
        &output.stderr,
    );
}

#[tokio::test]
async fn rebind_prefers_the_live_project_then_the_one_the_marker_names() {
    let twins = [
        json!([deleted_row(OTHER, "twin"), row(PROJECT, "twin", None)]),
        json!([deleted_row(OTHER, "twin"), deleted_row(PROJECT, "twin")]),
    ];
    for rows in twins {
        let place = Place::new();
        let body = json!({"root_path": place.root()});
        let output = run_retained(
            &words(&["rebind", "twin"]),
            &place,
            rows,
            post(Some(body), 200, rebound(ROOT)),
        )
        .await;
        assert_eq!(output.exit, 0, "{}", output.stderr);
        assert!(output
            .stdout
            .starts_with(&format!("Rebound twin ({PROJECT}) to {ROOT}\n")));
    }
    let output = run_retained(
        &words(&["rebind", "twin", "/synthetic/unmarked"]),
        &Place::new(),
        json!([deleted_row(OTHER, "twin"), deleted_row(PROJECT, "twin")]),
        None,
    )
    .await;
    assert_refused(
        &output,
        "ambiguous project name 'twin'; use a UUID or a PATH whose marker selects one\n",
    );
}

#[tokio::test]
async fn rebind_normalizes_an_absolute_path_and_leaves_the_rest_to_the_daemon() {
    for (path, sent) in [
        ("/synthetic/other/../checkout/", ROOT),
        ("checkout/../other", "checkout/../other"),
        ("~/checkout", "~/checkout"),
    ] {
        let message = format!("synthetic refusal of {sent}");
        let refusal = json!({"detail": {
            "error": "InvalidCheckoutRootError", "message": message
        }});
        let output = run_retained(
            &words(&["rebind", PROJECT, path]),
            &Place::new(),
            json!([deleted_row(PROJECT, "synthetic-project")]),
            post(Some(json!({"root_path": sent})), 400, refusal),
        )
        .await;
        assert_refused(&output, &format!("{message}\n"));
    }
}

#[tokio::test]
async fn rebind_without_a_machine_id_sends_no_write() {
    let place = Place::new();
    std::fs::remove_file(place.home.path().join("machine_id")).expect("remove machine ID");
    let output = run_retained(
        &words(&["rebind", PROJECT]),
        &place,
        json!([row(PROJECT, "synthetic-project", None)]),
        None,
    )
    .await;
    assert_refused(&output, "Local machine ID is unavailable\n");
}

#[tokio::test]
async fn purge_and_rebind_usage_errors_match_python_without_a_request() {
    const PURGE: &str = "Usage: gobby projects purge [OPTIONS] PROJECT_REF\n\
                         Try 'gobby projects purge --help' for help.\n\n";
    const REBIND: &str = "Usage: gobby projects rebind [OPTIONS] PROJECT_REF [PATH]\n\
                          Try 'gobby projects rebind --help' for help.\n\n";
    for (arguments, usage, message) in [
        (&["purge"][..], PURGE, "Missing argument 'PROJECT_REF'."),
        (&["purge", "a"], PURGE, "Missing option '--confirm'."),
        (&["rebind"], REBIND, "Missing argument 'PROJECT_REF'."),
        (
            &["rebind", "a", "b", "c"],
            REBIND,
            "Got unexpected extra argument (c)",
        ),
    ] {
        assert_usage_error(arguments, usage, message).await;
    }
}

/// Text holding a C0 control, a C1 control and a bidirectional override, and how it prints.
const RAW: &str = "é\u{1b}\u{9b}\u{202e}";
const SHOWN: &str = r"é\u{1b}\u{9b}\u{202e}";

#[tokio::test]
async fn list_escapes_text_before_padding() {
    let rows = json!([
        row(PROJECT, "é\u{1b}b", Some(&format!("/synthetic/{RAW}"))),
        row("id\u{7}", "plain", None),
    ]);
    let output = run_words(&["list"], rows).await;
    assert_eq!(output.exit, 0);
    assert_eq!(
        output.stdout,
        format!(
            "Found 2 project(s):\n\n  {}{} c5b00000-000  /synthetic/{SHOWN}\n  {}{} {}\n",
            r"é\u{1b}b",
            " ".repeat(12),
            "plain",
            " ".repeat(15),
            r"id\u{7}"
        )
    );
}

#[tokio::test]
async fn show_escapes_every_field() {
    let mut hostile = row("id\u{7}", RAW, Some(&format!("/synthetic/{RAW}")));
    hostile["created_at"] = json!("created\n");
    hostile["updated_at"] = json!("updated\r");
    let output = run_words(&["show", RAW], json!([hostile])).await;
    assert_eq!(output.exit, 0);
    assert_eq!(
        output.stdout,
        format!(
            "Project: {SHOWN}\n  ID: {}\n  Checkout: /synthetic/{SHOWN}\n  Created: {}\n  \
             Updated: {}\n",
            r"id\u{7}", r"created\n", r"updated\r"
        )
    );
}

#[tokio::test]
async fn show_escapes_an_unknown_reference() {
    let output = run_words(&["show", RAW], json!([])).await;
    assert_eq!(output.exit, 1);
    assert_eq!(output.stderr, format!("Project not found: {SHOWN}\n"));
}

#[tokio::test]
async fn rename_escapes_both_names_and_sends_the_new_one_unchanged() {
    let new_name = format!("new-{RAW}");
    let write = Write {
        method: "PATCH",
        body: Some(json!({"name": new_name})),
        status: 200,
        reply: json!({}),
    };
    let output = run_write(&words(&["rename", RAW, &new_name]), RAW, Some(write)).await;
    assert_eq!(output.exit, 0);
    assert_eq!(
        output.stdout,
        format!(
            "Renamed '{SHOWN}' -> 'new-{SHOWN}'\n\
             Note: Existing commits with [{SHOWN}-#N] won't auto-link to the new name.\n"
        )
    );
}

#[tokio::test]
async fn rename_escapes_a_taken_name() {
    let output = run_write(&words(&["rename", PROJECT, RAW]), RAW, None).await;
    assert_eq!(output.exit, 1);
    assert_eq!(
        output.stderr,
        format!("A project named '{SHOWN}' already exists.\n")
    );
}

#[tokio::test]
async fn delete_escapes_the_project_name() {
    let arguments = words(&["delete", PROJECT, "--confirm", RAW]);
    let output = run_write(&arguments, RAW, deletion(200, json!({}))).await;
    assert_eq!(output.exit, 0);
    assert_eq!(output.stdout, format!("Deleted project: {SHOWN}\n"));
}

#[tokio::test]
async fn delete_escapes_a_confirmation_mismatch() {
    let arguments = words(&["delete", PROJECT, "--confirm", "other\t"]);
    let output = run_write(&arguments, RAW, None).await;
    assert_eq!(output.exit, 1);
    assert_eq!(
        output.stderr,
        format!(
            "Confirmation mismatch: expected '{SHOWN}', got '{}'\n",
            r"other\t"
        )
    );
}

#[tokio::test]
async fn purge_refusals_escape_names() {
    let one = json!([deleted_row(PROJECT, RAW)]);
    let twins = json!([deleted_row(PROJECT, RAW), deleted_row(OTHER, RAW)]);
    for (reference, rows, stderr) in [
        (
            PROJECT,
            one,
            format!("Confirmation mismatch. Enter the exact project name: {SHOWN}\n"),
        ),
        (
            RAW,
            twins,
            format!("ambiguous project name '{SHOWN}'; use a UUID\n"),
        ),
        (RAW, json!([]), format!("Project not found: {SHOWN}\n")),
    ] {
        let arguments = words(&["purge", reference, "--confirm", "other"]);
        let output = run_retained(&arguments, &Place::new(), rows, None).await;
        assert_eq!(output.exit, 1);
        assert_eq!(output.stderr, stderr);
    }
}

#[tokio::test]
async fn rebind_escapes_the_project_and_the_returned_root() {
    let place = Place::new();
    let output = run_retained(
        &words(&["rebind", RAW]),
        &place,
        json!([row(PROJECT, RAW, None)]),
        post(
            Some(json!({"root_path": place.root()})),
            200,
            rebound(&format!("/synthetic/{RAW}")),
        ),
    )
    .await;
    assert_eq!(output.exit, 0);
    assert_eq!(
        output.stdout.lines().next(),
        Some(format!("Rebound {SHOWN} ({PROJECT}) to /synthetic/{SHOWN}").as_str())
    );
}

#[tokio::test]
async fn rebind_refusals_escape_names() {
    let twins = json!([deleted_row(PROJECT, RAW), deleted_row(OTHER, RAW)]);
    for (rows, stderr) in [
        (
            twins,
            format!(
                "ambiguous project name '{SHOWN}'; use a UUID or a PATH whose marker selects one\n"
            ),
        ),
        (json!([]), format!("Project not found: {SHOWN}\n")),
    ] {
        let arguments = words(&["rebind", RAW, UNUSED]);
        let output = run_retained(&arguments, &Place::new(), rows, None).await;
        assert_eq!(output.exit, 1);
        assert_eq!(output.stderr, stderr);
    }
}

#[tokio::test]
async fn usage_errors_escape_arguments() {
    let option = format!("--{RAW}");
    for (arguments, message) in [
        (vec![RAW], format!("No such command '{SHOWN}'.")),
        (
            vec![option.as_str()],
            format!("No such option '--{SHOWN}'."),
        ),
        (
            vec!["list", option.as_str()],
            format!("No such option '--{SHOWN}'."),
        ),
        (
            vec!["list", RAW, "b"],
            format!("Got unexpected extra arguments ({SHOWN} b)"),
        ),
    ] {
        let output = run(&words(&arguments), None).await;
        assert_eq!(output.exit, 2);
        assert_eq!(
            output.stderr.lines().last(),
            Some(format!("Error: {message}").as_str())
        );
    }
}

#[tokio::test]
async fn json_output_keeps_control_characters_as_json_escapes() {
    let rows = json!([row(PROJECT, RAW, Some(&format!("/synthetic/{RAW}")))]);
    let list = run_words(&["list", "--json"], rows.clone()).await;
    let show = run_words(&["show", PROJECT, "--json"], rows).await;
    let purge = run_retained(
        &words(&["purge", PROJECT, "--confirm", RAW]),
        &Place::new(),
        json!([deleted_row(PROJECT, RAW)]),
        post(None, 200, json!({"name": RAW})),
    )
    .await;
    for (output, name) in [(list, "/0/name"), (show, "/name"), (purge, "/name")] {
        assert_eq!(output.exit, 0);
        assert!(output
            .stdout
            .chars()
            .all(|character| matches!(character, '\n' | ' '..='~')));
        let printed: Value = serde_json::from_str(&output.stdout).expect("JSON output");
        assert_eq!(printed.pointer(name), Some(&json!(RAW)));
    }
}

#[tokio::test]
async fn daemon_refusals_are_escaped_once() {
    let refusal = json!({"detail": RAW});
    let delete = run_write(
        &words(&["delete", PROJECT, "--confirm", "plain"]),
        "plain",
        deletion(403, refusal.clone()),
    )
    .await;
    assert_eq!(delete.stderr, format!("{SHOWN}\n"));
    let purge = run_retained(
        &words(&["purge", PROJECT, "--confirm", "plain"]),
        &Place::new(),
        json!([deleted_row(PROJECT, "plain")]),
        post(None, 403, refusal),
    )
    .await;
    assert_eq!(purge.stderr, format!("Purge failed: {SHOWN}\n"));
}
