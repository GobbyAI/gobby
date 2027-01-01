use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::cli_golden::CliGolden;
use super::{tasks, OperatorClient, OperatorOutput, OperatorReply};
use crate::mock_daemon::MockDaemon;

const PROJECT: &str = "77ca7f5b-46b1-4ce0-ac98-e3d97afa022c";
const TASK_ID: &str = "69b61d36-6f54-4af4-b6a5-d502013a64b1";
const CREATED: &str = "2026-01-01T00:00:00+00:00";
const TOOL_PATH: &str = "/api/mcp/gobby-tasks/tools/get_task";

fn project_dir() -> TempDir {
    let cwd = tempfile::tempdir().expect("isolated cwd");
    let dot = cwd.path().join(".gobby");
    std::fs::create_dir(&dot).expect("project marker directory");
    std::fs::write(dot.join("project.json"), json!({"id": PROJECT}).to_string())
        .expect("project marker");
    cwd
}

const LIST_PATH: &str = "/api/operator/tasks/list";
const RESOLVE_PATH: &str = "/api/operator/tasks/resolve";

fn recorded_list_rows() -> Value {
    let golden = CliGolden::load("cli_v2_tasks_list_json").expect("recorded task list JSON");
    serde_json::from_str(&golden.response.stdout).expect("recorded full task rows")
}

async fn replay_list(case: &str, rows: Value) -> usize {
    let golden = CliGolden::load(case).expect("recorded task list case");
    assert_eq!(golden.invocation.cwd.as_deref(), Some("project"));
    let daemon = MockDaemon::start("operator").await;
    let makes_request = case != "cli_v2_tasks_list_bad_state";
    if makes_request {
        daemon.enqueue(
            "POST",
            LIST_PATH,
            200,
            json!({"rows": rows, "ancestors": []}),
        );
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = tasks::run_recorded(&golden.invocation.argv[1..], cwd.path(), &client).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);

    let requests = daemon.requests();
    if let Some(request) = requests.first() {
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, LIST_PATH);
        assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
        let body = request.body.as_ref().expect("operator list request body");
        assert_eq!(body["all_projects"], false);
        assert_eq!(
            body["closed"],
            if case == "cli_v2_tasks_list_closed" {
                json!(true)
            } else {
                Value::Null
            }
        );
        assert_eq!(
            body["include_ancestors"],
            case == "cli_v2_tasks_list_closed"
        );
    }
    requests.len()
}

#[tokio::test]
async fn list_replays_seeded_tasks() {
    assert_eq!(
        replay_list("cli_v2_tasks_list_seeded", recorded_list_rows()).await,
        1
    );
}

#[tokio::test]
async fn list_replays_closed_tasks() {
    let rows = recorded_list_rows();
    let closed = rows
        .as_array()
        .expect("full task rows")
        .iter()
        .filter(|row| row["state"]["is_closed"] == true)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        replay_list("cli_v2_tasks_list_closed", json!(closed)).await,
        1
    );
}

#[tokio::test]
async fn list_replays_full_row_json() {
    assert_eq!(
        replay_list("cli_v2_tasks_list_json", recorded_list_rows()).await,
        1
    );
}

#[tokio::test]
async fn list_replays_invalid_state_without_request() {
    assert_eq!(
        replay_list("cli_v2_tasks_list_bad_state", Value::Null).await,
        0
    );
}

#[tokio::test]
async fn tasks_backup_requires_a_value_after_output() {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    let context = crate::command::operator_dispatch::OperatorContext {
        cwd: cwd.path().to_owned(),
        gobby_home: cwd.path().join(".gobby"),
        config_path: None,
        bin_dir: cwd.path().join("bin"),
        search_path: None,
        session: None,
        daemon_url: Some(daemon.url().to_owned()),
        cargo_target_dir: None,
    };
    let arguments = [
        "tasks".to_owned(),
        "backup".to_owned(),
        "--output".to_owned(),
    ];

    let output = crate::command::operator_dispatch::run(&arguments, &context).await;

    assert_eq!(output.exit, 2);
    assert_eq!(output.stdout, "");
    assert!(output
        .stderr
        .ends_with("Error: Option '--output' requires an argument.\n"));
    assert!(daemon.requests().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn tasks_backup_dispatches_defaults_and_explicit_paths_offline() {
    use crate::command::operator_dispatch::{run, OperatorContext};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let project = project_dir();
    let cwd = project.path().join("nested");
    let gobby_home = project.path().join("gobby home");
    let bin_dir = gobby_home.join("bin");
    fs::create_dir(&cwd).expect("nested caller directory");
    fs::create_dir_all(&bin_dir).expect("isolated bin directory");
    let gdaemon = bin_dir.join("gdaemon");
    fs::write(
        &gdaemon,
        concat!(
            "#!/bin/sh\n",
            "[ \"$1\" = tasks-backup ] && [ \"$2\" = --output ] || exit 8\n",
            "printf '%s\\n' \"$4\" \"$5\" > \"$3\" || exit 9\n",
            "printf '7\\n'\n",
        ),
    )
    .expect("write the count-only fixture");
    fs::set_permissions(&gdaemon, fs::Permissions::from_mode(0o755))
        .expect("make the fixture executable");
    let default = gobby_home.join("backups").join(PROJECT).join("tasks.jsonl");
    fs::create_dir_all(default.parent().expect("default parent")).expect("backup directory");
    let context = OperatorContext {
        cwd,
        gobby_home,
        config_path: None,
        bin_dir,
        search_path: None,
        session: None,
        daemon_url: Some("invalid local listener URL".into()),
        cargo_target_dir: None,
    };

    let defaults = run(&["tasks".into(), "backup".into()], &context).await;
    assert_eq!(defaults.exit, 0, "{}", defaults.stderr);
    assert_eq!(defaults.stdout, "Backed up 7 tasks\n");
    assert_eq!(
        fs::read_to_string(default).expect("default output"),
        format!("--project-id\n{PROJECT}\n")
    );

    let explicit = run(
        &[
            "tasks".into(),
            "backup".into(),
            "--output".into(),
            "explicit output.jsonl".into(),
            "-q".into(),
        ],
        &context,
    )
    .await;
    assert_eq!(explicit.exit, 0, "{}", explicit.stderr);
    assert!(explicit.stdout.is_empty());
    let path = context.cwd.join("explicit output.jsonl");
    assert_eq!(
        fs::read_to_string(path).expect("caller-relative output"),
        format!("--project-id\n{PROJECT}\n")
    );

    let marker = project.path().join(".gobby/project.json");
    fs::write(&marker, [0xff]).expect("undecodable project marker");
    let blocked = context.cwd.join("blocked.jsonl");
    let invalid = run(
        &[
            "tasks".into(),
            "backup".into(),
            "--output".into(),
            "blocked.jsonl".into(),
        ],
        &context,
    )
    .await;
    assert_eq!(invalid.exit, 1);
    assert!(invalid.stdout.is_empty());
    assert_eq!(
        invalid.stderr,
        "Error: .gobby/project.json is not valid UTF-8\n"
    );
    assert!(!blocked.exists(), "invalid scope must not invoke the child");

    fs::remove_file(marker).expect("remove the isolated project marker");
    let all = run(
        &[
            "tasks".into(),
            "backup".into(),
            "--output".into(),
            "all.jsonl".into(),
        ],
        &context,
    )
    .await;
    assert_eq!(all.exit, 0, "{}", all.stderr);
    assert_eq!(all.stdout, "Backed up 7 tasks\n");
    assert_eq!(
        fs::read_to_string(context.cwd.join("all.jsonl")).expect("projectless output"),
        "\n\n"
    );
}

#[tokio::test]
async fn list_keeps_filtered_ancestors_out_of_the_task_count() {
    let daemon = MockDaemon::start("operator").await;
    let rows = recorded_list_rows();
    daemon.enqueue(
        "POST",
        LIST_PATH,
        200,
        json!({"rows": [&rows[1]], "ancestors": [&rows[0]]}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = tasks::run(
        &["list".into(), "--state".into(), "blocked".into()],
        cwd.path(),
        &client,
    )
    .await;
    assert!(output.stdout.starts_with("Found 1 blocked tasks:\n"));
    assert!(output.stdout.contains("Synthetic parent epic"));
    assert!(output.stdout.contains("└── Synthetic child task"));
    assert_eq!(output.exit, 0);
    assert!(output.stderr.is_empty());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0]
        .body
        .as_ref()
        .expect("operator list request body");
    assert_eq!(body["state"], "blocked");
    assert_eq!(body["include_ancestors"], true);
}

#[tokio::test]
async fn show_resolves_abbreviated_id() {
    let daemon = MockDaemon::start("operator").await;
    let prefix = &TASK_ID[..8];
    daemon.enqueue(
        "POST",
        RESOLVE_PATH,
        200,
        json!({"count": 1, "matches": [{"id": TASK_ID, "title": "Synthetic task"}]}),
    );
    daemon.enqueue(
        "POST",
        TOOL_PATH,
        200,
        json!({"success": true, "result": {
            "id": TASK_ID,
            "title": "Synthetic task",
            "priority": 2,
            "task_type": "task",
            "created_at": CREATED,
            "updated_at": CREATED,
            "state": {}
        }}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = tasks::run(&["show".into(), prefix.into()], cwd.path(), &client).await;
    assert!(
        output.stdout.starts_with("Task: Synthetic task\n"),
        "{}",
        output.stderr
    );
    assert_eq!(output.exit, 0);
    assert!(output.stderr.is_empty());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body, Some(json!({"prefix": prefix})));
    assert_eq!(
        requests[1].body,
        Some(json!({"task_id": TASK_ID, "brief": true}))
    );
}

#[tokio::test]
async fn show_reports_abbreviated_id_with_no_match() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        RESOLVE_PATH,
        200,
        json!({"count": 0, "matches": []}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = tasks::run(&["show".into(), "cafe".into()], cwd.path(), &client).await;
    assert_eq!(output.stderr, "Task 'cafe' not found\n");
    assert_eq!(output.exit, 0);
    assert!(output.stdout.is_empty());
    assert_eq!(daemon.requests().len(), 1);
}

#[tokio::test]
async fn show_reports_abbreviated_id_ambiguity() {
    let daemon = MockDaemon::start("operator").await;
    let matches = (1..=5)
        .map(|i| {
            json!({
                "id": format!("cafe0000-0000-4000-a000-{i:012}"),
                "title": format!("Synthetic task {i}")
            })
        })
        .collect::<Vec<_>>();
    daemon.enqueue(
        "POST",
        RESOLVE_PATH,
        200,
        json!({"count": 7, "matches": matches}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = tasks::run(&["show".into(), "cafe".into()], cwd.path(), &client).await;
    assert_eq!(
        output.stderr,
        concat!(
            "Ambiguous task ID 'cafe' matches 7 tasks:\n",
            "  cafe0000-0000-4000-a000-000000000001: Synthetic task 1\n",
            "  cafe0000-0000-4000-a000-000000000002: Synthetic task 2\n",
            "  cafe0000-0000-4000-a000-000000000003: Synthetic task 3\n",
            "  cafe0000-0000-4000-a000-000000000004: Synthetic task 4\n",
            "  cafe0000-0000-4000-a000-000000000005: Synthetic task 5\n",
            "  ... and 2 more\n"
        )
    );
    assert_eq!(output.exit, 0);
    assert!(output.stdout.is_empty());
    assert_eq!(daemon.requests().len(), 1);
}

async fn replay_show(case_name: &str, response: Value) -> usize {
    let golden = CliGolden::load(case_name).expect("recorded task show case");
    assert_eq!(golden.invocation.cwd.as_deref(), Some("project"));
    assert!(golden.invocation.stdin.is_none());
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", TOOL_PATH, 200, response);
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let (group, arguments) = golden
        .invocation
        .argv
        .split_first()
        .expect("group and args");
    assert_eq!(group, "tasks");
    let output = tasks::run(arguments, cwd.path(), &client).await;
    golden.assert_output(
        output.exit,
        &output
            .stdout
            .replace(TASK_ID, "@uuid:1@")
            .replace(CREATED, "@ts:1@"),
        &output.stderr,
    );
    let requests = daemon.requests();
    let request = requests.first().expect("task show request");
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, TOOL_PATH);
    assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
    assert_eq!(
        request.body,
        Some(json!({"task_id": arguments[1], "brief": true}))
    );
    let missing_argument = tasks::run(&["show".into()], cwd.path(), &client).await;
    assert_eq!(missing_argument.exit, 2);
    assert_eq!(
        daemon.requests().len(),
        requests.len(),
        "usage error sent no request"
    );
    requests.len()
}

#[tokio::test]
async fn show_child_matches_recorded_cli() {
    let requests = replay_show(
        "cli_v2_tasks_show_child",
        json!({
            "success": true,
            "result": {
                "id": TASK_ID, "seq_num": 2, "ref": "#2",
                "title": "Synthetic child task", "priority": 2, "task_type": "task",
                "created_at": CREATED, "updated_at": CREATED,
                "labels": ["synthetic-label"], "description": null,
                "state": {
                    "claimed_by_session_id": null, "is_blocked": true,
                    "is_escalated": false, "is_closed": false
                },
                "dependencies": {
                    "blocked_by": [{"ref": "#3", "state": {"is_closed": false}}],
                    "blocking": []
                }
            }
        }),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn show_missing_matches_recorded_cli() {
    let requests = replay_show(
        "cli_v2_tasks_show_unknown_task",
        json!({"success": false, "found": false, "error": "Task #99 not found in project"}),
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn operator_resolves_local_explicit_and_named_projects() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let nested = cwd.path().join("nested");
    std::fs::create_dir(&nested).expect("nested project directory");
    assert_eq!(
        client
            .resolve_project(&nested, None)
            .await
            .expect("local project")
            .as_deref(),
        Some(PROJECT)
    );
    assert_eq!(
        client
            .resolve_project(&nested, Some(PROJECT))
            .await
            .expect("explicit ID")
            .as_deref(),
        Some(PROJECT)
    );
    assert!(daemon.requests().is_empty());

    daemon.enqueue(
        "GET",
        "/api/projects",
        200,
        json!([{"id": PROJECT, "name": "synthetic-project"}]),
    );
    assert_eq!(
        client
            .resolve_project(&nested, Some("synthetic-project"))
            .await
            .expect("named project")
            .as_deref(),
        Some(PROJECT)
    );
    assert_eq!(daemon.requests().len(), 1);

    daemon.enqueue("GET", "/api/projects", 200, json!([]));
    let error = client
        .resolve_project(&nested, Some("unknown-project"))
        .await
        .expect_err("explicit misses do not fall back to the local project");
    assert_eq!(error.code, 2);
    assert_eq!(daemon.requests().len(), 2);
}

#[tokio::test]
async fn operator_escapes_the_project_argument_it_compares_unescaped() {
    const RAW: &str = "é\n\u{1b}\u{202e}";
    const SHOWN: &str = r"é\n\u{1b}\u{202e}";
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let row = json!({"id": PROJECT, "name": RAW});

    daemon.enqueue("GET", "/api/projects", 200, json!([row]));
    let found = client.resolve_project(cwd.path(), Some(RAW)).await;
    assert_eq!(found.expect("named project").as_deref(), Some(PROJECT));

    for (rows, problem) in [(json!([]), "unknown"), (json!([row, row]), "ambiguous")] {
        daemon.enqueue("GET", "/api/projects", 200, rows);
        let error = client
            .resolve_project(cwd.path(), Some(RAW))
            .await
            .expect_err("unresolved project");
        assert_eq!(error.code, 2);
        assert_eq!(error.message, format!("{problem} project: {SHOWN}"));
    }
}

#[tokio::test]
async fn operator_preserves_project_header_and_does_not_follow_redirect() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback listener");
    let address = listener.local_addr().expect("loopback address");
    let exchange = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("request");
        let mut reader = BufReader::new(stream);
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            let bytes = reader
                .read_line(&mut line)
                .await
                .expect("read request headers");
            if bytes == 0 || line == "\r\n" {
                break;
            }
            headers.push(line.to_ascii_lowercase());
        }
        let body = r#"{"code":"redirect","message":"move"}"#;
        let reply = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/elsewhere\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        reader
            .into_inner()
            .write_all(reply.as_bytes())
            .await
            .expect("redirect response");
        headers
    });
    let client =
        OperatorClient::new(&format!("http://{address}"), Some("operator")).expect("client");
    let reply = client
        .request(
            Method::GET,
            &["probe", "#2"],
            &[("view", "read")],
            Some(PROJECT),
            None,
        )
        .await
        .expect("original redirect response");
    assert_eq!(reply.status, StatusCode::FOUND);
    let headers = exchange.await.expect("exchange");
    assert_eq!(headers[0], "get /probe/%232?view=read http/1.1\r\n");
    assert!(headers.contains(&format!("x-gobby-project-id: {PROJECT}\r\n")));
    assert!(headers.contains(&"authorization: bearer operator\r\n".into()));
    for segment in [".", ".."] {
        let request = client
            .request(Method::GET, &["probe", segment], &[], None, None)
            .await;
        assert_eq!(
            request.err().expect("refuse normalized dot segments").code,
            2
        );
    }
}

#[tokio::test]
async fn operator_refuses_control_characters_in_path_segments() {
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("client");
    for segment in ["one\ttwo", "one\rtwo", "one\ntwo"] {
        let result = client
            .request(Method::GET, &["probe", segment], &[], None, None)
            .await;
        assert_eq!(
            result.err().map(|error| error.code),
            Some(2),
            "invalid segment {segment:?} must be rejected as usage"
        );
    }
    assert!(
        daemon.requests().is_empty(),
        "invalid segments sent no request"
    );
}

#[test]
fn operator_error_and_json_exit_contract() {
    let body = json!({"code": "route_not_permitted", "message": "operator only"});
    let reply = |status, body| OperatorReply {
        status,
        body,
        text: String::new(),
    };
    let error = reply(StatusCode::UNAUTHORIZED, Some(body.clone()))
        .into_json()
        .expect_err("401");
    assert_eq!(error.code, 3);
    assert!(error.message.contains("route_not_permitted"));
    let error = reply(StatusCode::FORBIDDEN, Some(body))
        .into_json()
        .expect_err("403");
    assert_eq!(error.code, 1);
    assert!(error.message.contains("operator only"));
    assert_eq!(
        reply(StatusCode::OK, None)
            .into_json()
            .expect_err("non-JSON")
            .code,
        3
    );
    let output = OperatorOutput::json(&json!({"ready": true})).expect("JSON output");
    assert_eq!(output.exit, 0);
    assert_eq!(output.stdout, "{\n  \"ready\": true\n}\n");
    assert!(output.stderr.is_empty());
    let output =
        OperatorOutput::json(&json!({"z": "é🚀", "a": true})).expect("ordered JSON output");
    assert_eq!(
        output.stdout,
        "{\n  \"z\": \"\\u00e9\\ud83d\\ude80\",\n  \"a\": true\n}\n"
    );
}

#[test]
fn operator_reads_recorded_case_without_explicit_cwd() {
    let golden = CliGolden::load("cli_v1a_health_not_running").expect("recorded health case");
    assert_eq!(golden.invocation.argv, ["health"]);
    assert!(golden.invocation.cwd.is_none());
}

#[tokio::test]
async fn list_escapes_terminal_fields_and_keeps_json_values() {
    let daemon = MockDaemon::start("operator").await;
    let row = json!({
        "id": TASK_ID, "seq_num": 2, "project_id": PROJECT,
        "title": "Résumé\nnext", "priority": 2,
        "state": {"owner_session_id": "session"}
    });
    let reply = json!({
        "rows": [&row], "ancestors": [],
        "projects": {PROJECT: "Test\rProject"},
        "sessions": {"session": "Agent\t#1"}
    });
    for _ in 0..2 {
        daemon.enqueue("POST", LIST_PATH, 200, reply.clone());
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let args = ["list", "--group", "project"].map(str::to_owned);
    let output = tasks::run_recorded(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(output.stdout.lines().count(), 3, "{}", output.stdout);
    assert!(output.stdout.contains(r"Test\rProject (1)"));
    assert!(output.stdout.contains(r"Résumé\nnext"));
    assert!(output.stdout.contains(r"Agent\t#1"));

    let args = ["list", "--json"].map(str::to_owned);
    let output = tasks::run_recorded(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    let decoded: Value = serde_json::from_str(&output.stdout).expect("task list JSON");
    assert_eq!(decoded, json!([row]));
}

#[tokio::test]
async fn show_escapes_fields_and_preserves_description_lines() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        TOOL_PATH,
        200,
        json!({
            "success": true,
            "result": {
                "id": TASK_ID, "seq_num": 2,
                "title": "Résumé\tReady", "priority": 2, "task_type": "task",
                "created_at": CREATED, "updated_at": CREATED,
                "labels": ["test\rlabel"], "description": "First line\nSecond\u{1b} line",
                "state": {"claimed_by_session_id": "Agent\n#1"},
                "dependencies": {"blocked_by": [{"ref": "Test\t#3", "state": {}}]}
            }
        }),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let args = ["show", TASK_ID].map(str::to_owned);
    let output = tasks::run(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "Task: Résumé\\tReady\nID: {TASK_ID}\nRef: #2\nOwner Session: Agent\\n#1\nBlocked: no\nEscalated: no\nClosed: no\nPriority: 2\nType: task\nCreated: {CREATED}\nUpdated: {CREATED}\nLabels: test\\rlabel\nBlocked By: Test\\t#3\n\nFirst line\nSecond\\u{{1b}} line\n"
        )
    );
}

#[tokio::test]
async fn show_escapes_ambiguous_titles_and_preserves_match_lines() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        RESOLVE_PATH,
        200,
        json!({"count": 2, "matches": [
            {"id": "cafe0000-0000-4000-a000-000000000001", "title": "Résumé\none"},
            {"id": "cafe0000-0000-4000-a000-000000000002", "title": "Second\u{85} title"}
        ]}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = tasks::run(&["show".into(), "cafe".into()], cwd.path(), &client).await;
    assert_eq!(output.exit, 0);
    assert_eq!(
        output.stderr,
        "Ambiguous task ID 'cafe' matches 2 tasks:\n  cafe0000-0000-4000-a000-000000000001: Résumé\\none\n  cafe0000-0000-4000-a000-000000000002: Second\\u{85} title\n"
    );
}

#[test]
fn operator_error_escapes_daemon_code_and_message() {
    let error = OperatorReply {
        status: StatusCode::FORBIDDEN,
        body: Some(json!({"code": "refused\r", "message": "Résumé\nblocked\u{202e}"})),
        text: String::new(),
    }
    .into_json()
    .expect_err("403");
    let output = OperatorOutput::from_error(error);
    assert_eq!(output.exit, 1);
    assert_eq!(output.stderr, "refused\\r: Résumé\\nblocked\\u{202e}\n");
}

const DEP_TREE: &str = "/api/mcp/gobby-tasks/tools/get_dependency_tree";
const DEP_CYCLES: &str = "/api/mcp/gobby-tasks/tools/check_dependency_cycles";
const DEP_ADD: &str = "/api/mcp/gobby-tasks/tools/add_dependency";
const DEP_REMOVE: &str = "/api/mcp/gobby-tasks/tools/remove_dependency";
const BLOCKER: &str = "c2000000-0000-4000-8000-000000000001";
const CHILD: &str = "c2000000-0000-4000-8000-000000000002";
const DEP_TARGET: &str = "c2000000-0000-4000-8000-000000000006";
const NO_COMMITS: &str = "c2000000-0000-4000-8000-000000000003";
const ONE_COMMIT: &str = "c2000000-0000-4000-8000-000000000004";
const MISSING: &str = "c2000000-0000-4000-8000-0000000000ff";
const COMMIT_SHA: &str = "427e27558468e475b080b5455c10a46e38c1733b";

async fn replay_task_relation(
    name: &str,
    calls: &[(&str, Value, Value)],
    substitutions: &[(&str, &str)],
) -> usize {
    let cwd = project_dir();
    replay_task_relation_in(name, calls, substitutions, cwd.path()).await
}

async fn replay_task_relation_in(
    name: &str,
    calls: &[(&str, Value, Value)],
    substitutions: &[(&str, &str)],
    cwd: &std::path::Path,
) -> usize {
    let golden = CliGolden::load(name).expect("recorded Tasks CLI case");
    let daemon = MockDaemon::start("operator").await;
    for (tool, _, response) in calls {
        daemon.enqueue("POST", tool, 200, response.clone());
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let (group, arguments) = golden
        .invocation
        .argv
        .split_first()
        .expect("group and args");
    assert_eq!(group, "tasks");
    let output = tasks::run(arguments, cwd, &client).await;
    let replace = |mut text: String| {
        for &(value, token) in substitutions {
            text = text.replace(value, token);
        }
        text
    };
    golden.assert_output(
        output.exit,
        &replace(output.stdout),
        &replace(output.stderr),
    );
    let requests = daemon.requests();
    for (request, (tool, arguments, _)) in requests.iter().zip(calls) {
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, *tool);
        assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
        assert_eq!(request.body.as_ref(), Some(arguments));
    }
    requests.len()
}

#[tokio::test]
async fn task_dep_group_replays_help_and_unknown_command_without_requests() {
    assert_eq!(
        replay_task_relation("cli_v2_tasks_dep_help", &[], &[]).await,
        0
    );
    assert_eq!(
        replay_task_relation("cli_v2_tasks_dep_unknown_subcommand", &[], &[]).await,
        0
    );
}

#[tokio::test]
async fn task_dep_tree_replays_blocked_child() {
    let requests = replay_task_relation(
        "cli_v2_tasks_dep_tree_blocked_child",
        &[
            (
                TOOL_PATH,
                json!({"task_id": "#2", "brief": true}),
                json!({"success": true, "result": {"id": CHILD, "title": "Synthetic child task"}}),
            ),
            (
                DEP_TREE,
                json!({"task_id": CHILD}),
                json!({"success": true, "result": {"id": CHILD, "blockers": [{"id": BLOCKER}]}}),
            ),
        ],
        &[],
    )
    .await;
    assert_eq!(requests, 2);
}

#[tokio::test]
async fn task_dep_tree_replays_missing_reference_without_reading_tree() {
    let requests = replay_task_relation(
        "cli_v2_tasks_dep_tree_unknown_task",
        &[(
            TOOL_PATH,
            json!({"task_id": "#99", "brief": true}),
            json!({"success": false, "result": {"found": false, "error": "Task #99 not found in project"}}),
        )],
        &[],
    )
    .await;
    assert_eq!(requests, 1);
}

fn resolved_dependency_end(reference: &str, id: &str) -> (&'static str, Value, Value) {
    (
        TOOL_PATH,
        json!({"task_id": reference, "brief": true}),
        json!({"success": true, "result": {"id": id, "title": "Synthetic task"}}),
    )
}

#[tokio::test]
async fn task_dep_add_replays_blocks() {
    let requests = replay_task_relation(
        "cli_v2_tasks_dep_add_blocks",
        &[
            resolved_dependency_end("#6", DEP_TARGET),
            resolved_dependency_end("#3", BLOCKER),
            (
                DEP_ADD,
                json!({"task_id": DEP_TARGET, "depends_on": BLOCKER, "dep_type": "blocks"}),
                json!({"success": true, "result": {
                    "added": true, "task_id": DEP_TARGET, "depends_on": BLOCKER, "dep_type": "blocks"
                }}),
            ),
        ],
        &[],
    )
    .await;
    assert_eq!(requests, 3);
}

#[tokio::test]
async fn task_dep_add_replays_unknown_blocker_without_writing() {
    let requests = replay_task_relation(
        "cli_v2_tasks_dep_add_unknown_blocker",
        &[
            resolved_dependency_end("#6", DEP_TARGET),
            (
                TOOL_PATH,
                json!({"task_id": "#99", "brief": true}),
                json!({"success": false, "result": {
                    "found": false, "error": "Task #99 not found in project"
                }}),
            ),
        ],
        &[],
    )
    .await;
    assert_eq!(requests, 2);
}

#[tokio::test]
async fn task_dep_add_checks_self_dependency_before_dependency_type() {
    let daemon = MockDaemon::start("operator").await;
    let (_, _, response) = resolved_dependency_end("#6", DEP_TARGET);
    daemon.enqueue("POST", TOOL_PATH, 200, response.clone());
    daemon.enqueue("POST", TOOL_PATH, 200, response);
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();

    let output = tasks::run(
        &[
            "dep".into(),
            "add".into(),
            "#6".into(),
            "#6".into(),
            "--type".into(),
            "unknown".into(),
        ],
        cwd.path(),
        &client,
    )
    .await;

    assert_eq!(output.exit, 0);
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, "Error: Task cannot depend on itself\n");
    assert_eq!(daemon.requests().len(), 2);
}

#[tokio::test]
async fn task_dep_add_reports_cycle() {
    let cycle = format!("Adding dependency {DEP_TARGET} blocks {BLOCKER} would create a cycle");
    let daemon = MockDaemon::start("operator").await;
    for (_, _, response) in [
        resolved_dependency_end("#6", DEP_TARGET),
        resolved_dependency_end("#3", BLOCKER),
    ] {
        daemon.enqueue("POST", TOOL_PATH, 200, response);
    }
    daemon.enqueue(
        "POST",
        DEP_ADD,
        200,
        json!({
            "success": false,
            "error": cycle,
            "error_code": "EXECUTION_ERROR",
            "server_name": "gobby-tasks",
            "tool_name": "add_dependency",
            "fallback_suggestions": [],
        }),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();

    let output = tasks::run(
        &["dep".into(), "add".into(), "#6".into(), "#3".into()],
        cwd.path(),
        &client,
    )
    .await;

    assert_eq!(output.exit, 1, "{}", output.stderr);
    assert!(output.stdout.is_empty(), "{}", output.stdout);
    assert!(output.stderr.contains(&cycle), "{}", output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].target, DEP_ADD);
    assert_eq!(
        requests[2].body.as_ref(),
        Some(&json!({"task_id": DEP_TARGET, "depends_on": BLOCKER, "dep_type": "blocks"}))
    );
}

#[tokio::test]
async fn task_dep_remove_replays_linked_edge() {
    let requests = replay_task_relation(
        "cli_v2_tasks_dep_remove_linked",
        &[
            resolved_dependency_end("#2", CHILD),
            resolved_dependency_end("#3", BLOCKER),
            (
                DEP_REMOVE,
                json!({"task_id": CHILD, "depends_on": BLOCKER}),
                json!({"success": true, "result": {
                    "removed": true, "task_id": CHILD, "depends_on": BLOCKER
                }}),
            ),
        ],
        &[],
    )
    .await;
    assert_eq!(requests, 3);
}

#[tokio::test]
async fn task_dep_remove_replays_absent_edge_as_success() {
    let requests = replay_task_relation(
        "cli_v2_tasks_dep_remove_not_linked",
        &[
            resolved_dependency_end("#6", DEP_TARGET),
            resolved_dependency_end("#3", BLOCKER),
            (
                DEP_REMOVE,
                json!({"task_id": DEP_TARGET, "depends_on": BLOCKER}),
                json!({"success": true, "result": {
                    "removed": true, "task_id": DEP_TARGET, "depends_on": BLOCKER
                }}),
            ),
        ],
        &[],
    )
    .await;
    assert_eq!(requests, 3);
}

#[tokio::test]
async fn task_dep_cycles_replays_no_cycles() {
    let requests = replay_task_relation(
        "cli_v2_tasks_dep_cycles_none",
        &[(
            DEP_CYCLES,
            json!({}),
            json!({"success": true, "result": {"has_cycles": false}}),
        )],
        &[],
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn task_dep_cycles_replays_extra_argument_without_request() {
    assert_eq!(
        replay_task_relation("cli_v2_tasks_dep_cycles_extra_argument", &[], &[]).await,
        0
    );
}

#[tokio::test]
async fn task_dep_cycles_prints_short_ids_to_stderr() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "POST",
        DEP_CYCLES,
        200,
        json!({"success": true, "result": {"has_cycles": true, "cycles": [[TASK_ID, BLOCKER, TASK_ID]]}}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = tasks::run(&["dep".into(), "cycles".into()], cwd.path(), &client).await;
    assert_eq!(output.exit, 0);
    assert!(output.stdout.is_empty(), "{}", output.stdout);
    assert_eq!(
        output.stderr,
        "Found 1 dependency cycles:\n  69b61d36 -> c2000000 -> 69b61d36\n"
    );
}

#[tokio::test]
async fn task_commit_group_replays_help_and_unknown_command_without_requests() {
    assert_eq!(
        replay_task_relation("cli_v2_tasks_commit_help", &[], &[]).await,
        0
    );
    assert_eq!(
        replay_task_relation("cli_v2_tasks_commit_unknown_subcommand", &[], &[]).await,
        0
    );
}

#[tokio::test]
async fn task_commit_list_replays_linked_and_unlinked_tasks() {
    for (case, task, commits) in [
        ("list_linked", ONE_COMMIT, json!([COMMIT_SHA])),
        ("list_none_linked", NO_COMMITS, json!([])),
    ] {
        let requests = replay_task_relation(
            &format!("cli_v2_tasks_commit_{case}"),
            &[(
                TOOL_PATH,
                json!({"task_id": task, "brief": false}),
                json!({"success": true, "result": {"id": task, "commits": commits}}),
            )],
            &[(task, "@uuid:1@"), (COMMIT_SHA, "@sha:1@")],
        )
        .await;
        assert_eq!(requests, 1);
    }
}

#[tokio::test]
async fn task_commit_list_replays_missing_reference() {
    let requests = replay_task_relation(
        "cli_v2_tasks_commit_list_unknown_task",
        &[(
            TOOL_PATH,
            json!({"task_id": MISSING, "brief": false}),
            json!({"success": false, "result": {"found": false, "error": "Task not found"}}),
        )],
        &[(MISSING, "@uuid:1@")],
    )
    .await;
    assert_eq!(requests, 1);
}

const COMMIT_LINK: &str = "/api/operator/tasks/commit/link";
const COMMIT_AUTO: &str = "/api/operator/tasks/commit/auto";
const COMMIT_UNLINK: &str = "/api/operator/tasks/commit/unlink";
const RECORDED_COMMIT: &str = "26ef6873dd35f86efbc5cd66a5849f88ba4f2d73";

#[tokio::test]
async fn task_commit_auto_replays_project_scan_without_mentions() {
    let requests = replay_task_relation(
        "cli_v2_tasks_commit_auto_no_mentions",
        &[(
            COMMIT_AUTO,
            json!({}),
            json!({"linked_tasks": {}, "total_linked": 0, "skipped": 0, "skipped_refs": {}}),
        )],
        &[],
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn task_commit_auto_replays_unknown_option_without_request() {
    assert_eq!(
        replay_task_relation("cli_v2_tasks_commit_auto_unknown_option", &[], &[]).await,
        0
    );
}

#[tokio::test]
async fn task_commit_link_replays_linked_commit() {
    let requests = replay_task_relation(
        "cli_v2_tasks_commit_link_head",
        &[(
            COMMIT_LINK,
            json!({"task_id": NO_COMMITS, "commit_sha": RECORDED_COMMIT}),
            json!({"task_id": NO_COMMITS, "commits": ["26ef687"], "declared_candidate": null}),
        )],
        &[(NO_COMMITS, "@uuid:1@")],
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn task_commit_link_replays_unresolved_commit() {
    let requests = replay_task_relation(
        "cli_v2_tasks_commit_link_unresolved_sha",
        &[(
            COMMIT_LINK,
            json!({"task_id": NO_COMMITS, "commit_sha": "deadbeef"}),
            json!({"error": "Invalid or unresolved commit SHA: deadbeef"}),
        )],
        &[],
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn task_commit_unlink_replays_linked_commit() {
    let requests = replay_task_relation(
        "cli_v2_tasks_commit_unlink_linked",
        &[(
            COMMIT_UNLINK,
            json!({"task_id": ONE_COMMIT, "commit_sha": RECORDED_COMMIT, "reason": "Moved"}),
            json!({"task_id": ONE_COMMIT, "commits": [], "unlinked": RECORDED_COMMIT}),
        )],
        &[(ONE_COMMIT, "@uuid:1@"), (RECORDED_COMMIT, "@sha:1@")],
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn task_commit_unlink_replays_missing_reason_without_request() {
    assert_eq!(
        replay_task_relation("cli_v2_tasks_commit_unlink_missing_reason", &[], &[]).await,
        0
    );
}

#[tokio::test]
async fn task_commit_auto_replays_from_a_linked_worktree_subdirectory() {
    let fixture = tempfile::tempdir().expect("isolated worktree fixture");
    let root = fixture.path().canonicalize().expect("fixture root");
    let checkout = root.join("linked");
    let main = root.join("main");
    std::fs::create_dir(&main).expect("main checkout directory");
    for arguments in [
        vec!["init", "-q"],
        vec![
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
            "--allow-empty",
        ],
        vec![
            "worktree",
            "add",
            "-q",
            "--detach",
            checkout.to_str().expect("UTF-8 checkout"),
            "HEAD",
        ],
    ] {
        let output = std::process::Command::new("git")
            .current_dir(&main)
            .args(arguments)
            .output()
            .expect("run fixture Git");
        assert!(output.status.success(), "{output:?}");
    }
    let marker = checkout.join(".gobby");
    std::fs::create_dir(&marker).expect("linked-worktree marker directory");
    std::fs::write(
        marker.join("project.json"),
        json!({"id": PROJECT}).to_string(),
    )
    .expect("linked-worktree project marker");
    let nested = checkout.join("nested");
    std::fs::create_dir(&nested).expect("linked-worktree subdirectory");
    let requests = replay_task_relation_in(
        "cli_v2_tasks_commit_auto_no_mentions",
        &[(
            COMMIT_AUTO,
            json!({"project_path": checkout}),
            json!({"linked_tasks": {}, "total_linked": 0, "skipped": 0, "skipped_refs": {}}),
        )],
        &[],
        &nested,
    )
    .await;
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn task_dep_cycles_reports_server_status_without_backend_body() {
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("POST", DEP_CYCLES, 500, json!({"detail": "backend detail"}));
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = project_dir();
    let output = tasks::run(&["dep".into(), "cycles".into()], cwd.path(), &client).await;
    assert_eq!(output.exit, 1);
    assert!(output.stdout.is_empty(), "{}", output.stdout);
    assert!(output.stderr.contains("HTTP 500"), "{}", output.stderr);
    assert!(
        !output.stderr.contains("backend detail"),
        "{}",
        output.stderr
    );
}
