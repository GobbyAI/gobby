//! Python pipeline CLI parity at the installed-name entry point.

use serde_json::{json, Value};

use crate::config_verb::{assert_exit, text, OperatorProgram};
use crate::mock_daemon::MockDaemon;

const TOKEN: &str = "pipeline-fixture-operator";
const PROJECT: &str = "32a40000-0000-4000-8000-000000000101";
const PIPELINE: &str = "synthetic-operator-pipeline";
const DEFINITIONS: &str = "/api/pipelines/definitions";
const RUN: &str = "/api/pipelines/run";

fn project(program: &OperatorProgram) {
    std::fs::create_dir(program.cwd().join(".gobby")).expect("create marker directory");
    std::fs::write(
        program.cwd().join(".gobby/project.json"),
        json!({"id": PROJECT, "name": "fixture pipeline project"}).to_string(),
    )
    .expect("write project marker");
}

fn row(id: &str, project_id: Option<&str>, enabled: bool, tag: &str) -> Value {
    json!({
        "id": id,
        "name": PIPELINE,
        "project_id": project_id,
        "enabled": enabled,
        "tags": [tag],
        "definition_json": json!({
            "description": "synthetic pipeline fixture",
            "priority": 5,
            "steps": [{"id": "describe", "exec": "printf ready"}],
        }).to_string(),
    })
}

#[tokio::test]
async fn catalog_prefers_project_definitions_and_filters_tags_after_deduplication() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    project(&program);
    let target = format!("{DEFINITIONS}?enabled=true&project_id={PROJECT}");
    let rows = json!({"definitions": [
        row("project-row", Some(PROJECT), true, "project-fixture"),
        row("global-row", None, true, "global-fixture"),
        {"id": "broken-row", "name": "synthetic-invalid", "definition_json": "not JSON"},
    ]});
    daemon.enqueue("GET", &target, 200, rows.clone());
    daemon.enqueue("GET", &target, 200, rows);
    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["pipelines", "list", "--tag", "project-fixture", "--json"],
        )
        .await;
    assert_exit(&output, 0);
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("catalog JSON");
    assert_eq!(
        parsed,
        json!({"count": 1, "pipelines": [{
            "name": PIPELINE, "description": "synthetic pipeline fixture", "is_project": true,
            "path": "db:/project-row", "step_count": 1,
        }]})
    );
    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["pipelines", "list", "--tag", "global-fixture"],
        )
        .await;
    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout), "No pipelines found.\n");
    assert_eq!(
        daemon
            .requests()
            .iter()
            .filter(|request| request.target == target)
            .count(),
        2
    );
}

#[tokio::test]
async fn catalog_refuses_a_malformed_daemon_envelope() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    daemon.enqueue(
        "GET",
        &format!("{DEFINITIONS}?enabled=true"),
        200,
        json!({"definitions": "bad"}),
    );
    let output = program
        .run(daemon.url(), Some(TOKEN), &["pipelines", "list", "--json"])
        .await;
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr)
        .contains("Pipeline catalog request failed in daemon: invalid response:"));
}

#[cfg(unix)]
fn offline_catalog(program: &OperatorProgram) {
    project(program);
    let rows = json!({"definitions": [
        row("global-row", None, true, "global-fixture"),
        row("project-row", Some(PROJECT), true, "project-fixture"),
        row("disabled-row", Some(PROJECT), false, "project-fixture"),
    ]});
    program.install_gdaemon(&format!(
        "test \"$#\" -eq 3 && test \"$1\" = pipeline-catalog && test \"$2\" = --project-id && test \"$3\" = {PROJECT} || exit 41\ncat <<'CATALOG'\n{rows}\nCATALOG"
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn catalog_lists_project_definitions_when_the_daemon_is_unreachable() {
    let program = OperatorProgram::new();
    offline_catalog(&program);
    let socket = tokio::net::TcpSocket::new_v4().expect("create fixture socket");
    socket
        .bind("127.0.0.1:0".parse().expect("loopback address"))
        .expect("reserve fixture port without listening");
    let address = format!("http://{}", socket.local_addr().expect("bound address"));
    let output = program
        .run(
            &address,
            Some(TOKEN),
            &["pipelines", "list", "--tag", "project-fixture", "--json"],
        )
        .await;
    assert_exit(&output, 0);
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("offline catalog JSON");
    assert_eq!(
        parsed,
        json!({"count": 1, "pipelines": [{
            "name": PIPELINE, "description": "synthetic pipeline fixture", "is_project": true,
            "path": "db:/project-row", "step_count": 1,
        }]})
    );
}

#[cfg(unix)]
#[tokio::test]
async fn catalog_lists_definitions_after_the_daemon_drops_the_reply() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let program = OperatorProgram::new();
    offline_catalog(&program);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fixture listener");
    let address = format!("http://{}", listener.local_addr().expect("bound address"));
    let unanswered = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept catalog request");
        let mut stream = BufReader::new(stream);
        let mut request = String::new();
        stream
            .read_line(&mut request)
            .await
            .expect("read request line");
        request
    });
    let output = program
        .run(&address, Some(TOKEN), &["pipelines", "list"])
        .await;
    assert_eq!(
        unanswered.await.expect("request capture"),
        format!("GET {DEFINITIONS}?enabled=true&project_id={PROJECT} HTTP/1.1\r\n")
    );
    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout), format!("Found 1 pipeline(s):\n\n  {PIPELINE} (1 steps) [project]\n    synthetic pipeline fixture\n"));
}

#[tokio::test]
async fn run_resolves_disabled_project_scope_before_parsing_inputs() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    project(&program);
    daemon.enqueue(
        "GET",
        DEFINITIONS,
        200,
        json!({"definitions": [
            row("global-row", None, true, "fixture"),
            row("project-row", Some(PROJECT), false, "fixture"),
        ]}),
    );
    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["pipelines", "run", PIPELINE, "-i", "bad"],
        )
        .await;
    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr),
        format!("Pipeline '{PIPELINE}' is disabled.\n")
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(
        requests[0].target,
        format!("{DEFINITIONS}?project_id={PROJECT}")
    );
}

#[tokio::test]
async fn run_posts_trimmed_inputs_and_returns_approval_or_terminal_state() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    project(&program);
    let waiting = json!({"execution_id": "synthetic-run", "status": "waiting_approval", "step_id": "confirm", "message": "Approve fixture?", "token": "synthetic-next-token"});
    let failed =
        json!({"execution_id": "synthetic-run", "status": "failed", "pipeline_name": PIPELINE});
    for (status, result) in [(202, waiting), (200, failed.clone())] {
        daemon.enqueue(
            "GET",
            DEFINITIONS,
            200,
            json!({"definitions": [row("project-row", Some(PROJECT), true, "fixture")]}),
        );
        daemon.enqueue("POST", RUN, status, result);
    }

    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &[
                "pipelines",
                "run",
                PIPELINE,
                "-i",
                " mode = first ",
                "-i",
                "mode= final=value ",
            ],
        )
        .await;
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(stdout.contains("waiting for approval"), "{stdout}");
    assert!(
        stdout.contains("To approve: gobby pipelines approve synthetic-next-token"),
        "{stdout}"
    );
    assert!(
        stdout.contains("To reject:  gobby pipelines reject synthetic-next-token"),
        "{stdout}"
    );
    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["pipelines", "run", PIPELINE, "--json"],
        )
        .await;
    assert_exit(&output, 1);
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("failed run JSON");
    assert_eq!(parsed, failed);
    let requests = daemon.requests();
    let posts: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "POST")
        .collect();
    assert_eq!(posts.len(), 2);
    for (post, inputs) in posts
        .iter()
        .zip([json!({"mode": "final=value"}), json!({})])
    {
        assert_eq!(post.target, RUN);
        assert_eq!(
            post.body,
            Some(json!({"name": PIPELINE, "project_id": PROJECT, "inputs": inputs}))
        );
    }
}

#[tokio::test]
async fn decision_posts_one_url_safe_token_and_only_json_shows_a_next_token() {
    const APPROVAL_TOKEN: &str = "synthetic_fixture-Once1";
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let answer = json!({"execution_id": "synthetic-run", "status": "waiting_approval", "token": "synthetic-next-token"});
    let approve = format!("/api/pipelines/approve/{APPROVAL_TOKEN}");
    let reject = format!("/api/pipelines/reject/{APPROVAL_TOKEN}");
    daemon.enqueue("POST", &approve, 200, answer.clone());
    daemon.enqueue("POST", &reject, 202, answer.clone());
    let approved = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["pipelines", "approve", APPROVAL_TOKEN],
        )
        .await;
    assert_exit(&approved, 0);
    assert_eq!(
        text(&approved.stdout),
        "✓ Pipeline approved\n  Execution ID: synthetic-run\n  Status: waiting_approval\n"
    );
    let rejected = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["pipelines", "reject", APPROVAL_TOKEN, "--json"],
        )
        .await;
    assert_exit(&rejected, 0);
    let parsed: Value = serde_json::from_slice(&rejected.stdout).expect("decision JSON");
    assert_eq!(parsed, answer);
    let requests = daemon.requests();
    let posts: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "POST")
        .collect();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].target, approve);
    assert_eq!(posts[1].target, reject);
    for request in posts {
        assert!(request.body.is_none());
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer pipeline-fixture-operator")
        );
    }
}

#[tokio::test]
async fn decision_refusal_scrubs_server_token_echoes_and_rejects_invalid_segments() {
    const APPROVAL_TOKEN: &str = "synthetic_fixture-Deny1";
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    for invalid in [
        "",
        ".",
        "..",
        "synthetic/invalid",
        "synthetic%2Finvalid",
        "synthetic=padding",
        "synthétic",
    ] {
        let output = program
            .run(
                daemon.url(),
                Some(TOKEN),
                &["pipelines", "approve", invalid],
            )
            .await;
        assert_exit(&output, 1);
        assert!(output.stdout.is_empty());
        if invalid.len() > 2 {
            let error = text(&output.stderr);
            assert!(!error.contains(invalid), "invalid token echoed: {error}");
        }
    }
    assert!(daemon.requests().is_empty());

    let target = format!("/api/pipelines/reject/{APPROVAL_TOKEN}");
    daemon.enqueue(
        "POST",
        &target,
        403,
        json!({"detail": format!("fixture denied {APPROVAL_TOKEN}")}),
    );
    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["pipelines", "reject", APPROVAL_TOKEN],
        )
        .await;
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    let error = text(&output.stderr);
    assert!(
        error.contains("Pipeline reject failed in daemon:"),
        "{error}"
    );
    assert!(!error.contains(APPROVAL_TOKEN), "{error}");
    assert_eq!(
        daemon
            .requests()
            .iter()
            .filter(|request| request.method == "POST")
            .count(),
        1
    );
}

#[tokio::test]
async fn import_converts_lobster_locally_and_preserves_an_output_on_invalid_input() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let source = program.cwd().join("source.lobster");
    std::fs::write(
        &source,
        concat!(
            "name: synthetic-conversion\n",
            "description: synthetic local import\n",
            "version: 99\n",
            "resume_on_restart: true\n",
            "args: {mode: sample}\n",
            "steps:\n",
            "  - id: collect\n",
            "    command: printf collected\n",
            "  - id: show\n",
            "    command: cat\n",
            "    stdin: $collect.stdout\n",
            "    condition: $collect.stdout_count\n",
            "    approval: true\n",
        ),
    )
    .expect("write Lobster fixture");
    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &[
                "pipelines",
                "import",
                "source.lobster",
                "-o",
                "converted/rule.yaml",
            ],
        )
        .await;
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        "✓ Imported 'synthetic-conversion'\n  Saved to: converted/rule.yaml\n"
    );
    let dest = program.cwd().join("converted/rule.yaml");
    let generated = std::fs::read(&dest).expect("converted YAML");
    let parsed: Value = serde_yaml::from_slice(&generated).expect("parse converted YAML");
    assert_eq!(
        parsed,
        json!({
            "name": "synthetic-conversion", "type": "pipeline", "version": "1.0",
            "description": "synthetic local import", "inputs": {"mode": "sample"},
            "steps": [
                {"id": "collect", "exec": "printf collected"},
                {"id": "show", "exec": "cat", "input": "$collect.output", "condition": "$collect.stdout_count", "approval": {"required": true}},
            ],
        })
    );
    std::fs::write(&source, "[bad, input]\n").expect("write invalid fixture");
    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &[
                "pipelines",
                "import",
                "source.lobster",
                "-o",
                "converted/rule.yaml",
            ],
        )
        .await;
    assert_exit(&output, 1);
    assert!(text(&output.stderr).contains("expected YAML object"));
    assert_eq!(std::fs::read(dest).expect("preserved output"), generated);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn decision_does_not_follow_redirects_or_resend_after_a_lost_reply() {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    const SECRET: &str = "synthetic-transport-token";
    const PATH: &str = "/api/pipelines/approve/synthetic-transport-token";
    for redirect in [true, false] {
        let program = OperatorProgram::new();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("isolated listener");
        let url = format!("http://{}", listener.local_addr().expect("bound port"));
        let (seen, mut requests) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = BufReader::new(stream);
                let mut request_line = String::new();
                if stream.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                seen.send(request_line.trim_end().to_owned())
                    .expect("record request");
                let response = if request_line.starts_with("GET /health ") {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"status\":\"healthy\"}"
                } else if redirect && request_line.starts_with("POST /api/pipelines/approve/") {
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: /unexpected-follow\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    continue;
                };
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .expect("reply to request");
            }
        });
        let mut command = program.command(&url, Some(TOKEN), &["pipelines", "approve", SECRET]);
        command.env("RUST_LOG", "debug").kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(5), command.output()).await;
        server.abort();
        let output = output
            .expect("decision subprocess finished")
            .expect("run decision");
        assert_exit(&output, 1);
        assert!(output.stdout.is_empty());
        let error = text(&output.stderr);
        assert!(!error.contains(SECRET) && !error.contains(&url), "{error}");
        if !redirect {
            assert!(error.contains("outcome unknown"), "{error}");
            assert!(error.contains("gobby pipelines runs list"), "{error}");
        }
        let mut decision_requests = Vec::new();
        while let Ok(request) = requests.try_recv() {
            if !request.starts_with("GET /health ") {
                decision_requests.push(request);
            }
        }
        assert_eq!(decision_requests, [format!("POST {PATH} HTTP/1.1")]);
    }
}

#[tokio::test]
async fn import_without_output_requires_a_project_and_writes_the_default_file() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    std::fs::write(
        program.cwd().join("fixture.lobster"),
        "name: synthetic-default-import\nsteps: [{id: step, command: 'printf local'}]\n",
    )
    .expect("write local fixture");
    let args = ["pipelines", "import", "fixture.lobster"];
    let output = program.run(daemon.url(), Some(TOKEN), &args).await;
    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr),
        "Not in a Gobby project. Use --output to specify destination.\n"
    );
    assert!(output.stdout.is_empty());

    project(&program);
    let output = program.run(daemon.url(), Some(TOKEN), &args).await;
    assert_exit(&output, 0);
    let path = program
        .cwd()
        .join(".gobby/workflows/synthetic-default-import.yaml");
    let converted = std::fs::read(&path).expect("default converted file");
    let parsed: Value = serde_yaml::from_slice(&converted).expect("parse default output");
    assert_eq!(parsed["steps"][0]["exec"], "printf local");
    assert!(daemon.requests().is_empty());
}
