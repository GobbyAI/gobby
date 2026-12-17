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

async fn replay_show(case_name: &str, response: Value) {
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
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, TOOL_PATH);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer operator")
    );
    assert_eq!(
        requests[0].body,
        Some(json!({"task_id": arguments[1], "brief": true}))
    );
    let missing_argument = tasks::run(&["show".into()], cwd.path(), &client).await;
    assert_eq!(missing_argument.exit, 2);
    assert_eq!(daemon.requests().len(), 1, "usage error sent no request");
}

#[tokio::test]
async fn show_child_matches_recorded_cli() {
    replay_show(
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
}

#[tokio::test]
async fn show_missing_matches_recorded_cli() {
    replay_show(
        "cli_v2_tasks_show_unknown_task",
        json!({"success": false, "found": false, "error": "Task #99 not found in project"}),
    )
    .await;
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

#[test]
fn operator_error_and_json_exit_contract() {
    let body = json!({"code": "route_not_permitted", "message": "operator only"});
    let reply = |status, body| OperatorReply { status, body };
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
