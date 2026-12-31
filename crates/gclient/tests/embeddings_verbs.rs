//! Embeddings parity at the operator CLI, with only local test doubles.

use crate::config_verb::{assert_exit, text, OperatorProgram};
use crate::mock_daemon::MockDaemon;
use crate::sessions_verbs::cli_golden::CliGolden;
use serde_json::{json, Value};

const TOKEN: &str = "embeddings-fixture-operator";
const SWITCH_START: &str = "/api/embeddings/switch/start";

async fn run_golden_without_http(case: &str) -> (CliGolden, std::process::Output) {
    let golden = CliGolden::load(case).expect("recorded embeddings CLI case");
    let args: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
    let daemon = MockDaemon::start(TOKEN).await;
    let output = OperatorProgram::new()
        .run(daemon.url(), Some(TOKEN), &args)
        .await;
    assert_eq!(daemon.http_request_count(), 0);
    (golden, output)
}

async fn replay_without_http(case: &str) {
    let (golden, output) = run_golden_without_http(case).await;
    golden.assert_output(
        output.status.code().expect("command exit code"),
        text(&output.stdout),
        text(&output.stderr),
    );
}

#[tokio::test]
async fn group_help_and_unknown_command_match_recordings() {
    replay_without_http("cli_v4_embeddings_help").await;
    replay_without_http("cli_v4_embeddings_unknown_subcommand").await;
}

#[tokio::test]
async fn unknown_options_match_recordings() {
    replay_without_http("cli_v4_embeddings_catalog_unknown_option").await;
    replay_without_http("cli_v4_embeddings_doctor_unknown_option").await;
    replay_without_http("cli_v4_embeddings_switch_unknown_option").await;
}

#[tokio::test]
async fn catalog_matches_recording_without_http() {
    let (golden, output) = run_golden_without_http("cli_v4_embeddings_catalog_catalog").await;
    let catalog: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../gai/contracts/embedding_catalog.v1.json"
    )))
    .expect("read the native catalog fixture");
    let entries = catalog["summary"].as_array().expect("catalog entries");
    let mut stdout = text(&output.stdout).to_owned();
    for (index, entry) in entries.iter().enumerate() {
        let hash = entry["gguf_sha256"].as_str().expect("catalog digest");
        let token = format!("@sha:{}@", index + 1);
        stdout = stdout.replace(
            &format!("\"gguf_sha256\": \"{hash}\""),
            &format!("\"gguf_sha256\": \"{token}\""),
        );
    }
    golden.assert_output(
        output.status.code().expect("command exit code"),
        &stdout,
        text(&output.stderr),
    );
}

#[tokio::test]
async fn switch_missing_key_matches_recording_without_http() {
    replay_without_http("cli_v4_embeddings_switch_missing_key").await;
}

#[cfg(unix)]
async fn run_doctor_with_fixture(stdout: &str, stderr: &str, exit: i32) -> std::process::Output {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().expect("temporary operator home");
    let executable = home.path().join("gobby");
    std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &executable).expect("copy gclient as gobby");
    let bin_dir = home.path().join("bin");
    std::fs::create_dir(&bin_dir).expect("create fixture bin directory");
    let one_shot = bin_dir.join("gdaemon");
    let script = format!(
        "#!/bin/sh\n[ \"$#\" -eq 1 ] && [ \"$1\" = embeddings-doctor ] || exit 97\n\
         [ \"$GOBBY_HOME/bin/gdaemon\" -ef \"$0\" ] || exit 98\n\
         cat <<'DOCTOR_STDOUT'\n{stdout}DOCTOR_STDOUT\n\
         cat >&2 <<'DOCTOR_STDERR'\n{stderr}DOCTOR_STDERR\nexit {exit}\n"
    );
    std::fs::write(&one_shot, script).expect("write fake one-shot");
    std::fs::set_permissions(&one_shot, std::fs::Permissions::from_mode(0o700))
        .expect("make fake one-shot executable");

    tokio::process::Command::new(&executable)
        .args(["embeddings", "doctor"])
        .current_dir(home.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_NATIVE_BIN_DIR", &bin_dir)
        .output()
        .await
        .expect("run operator doctor")
}

#[cfg(unix)]
#[tokio::test]
async fn unresolved_doctor_matches_recording_through_local_one_shot() {
    let golden =
        CliGolden::load("cli_v4_embeddings_doctor_unresolved").expect("recorded unresolved doctor");
    let output = run_doctor_with_fixture(&golden.response.stdout, "", 10).await;
    golden.assert_output(
        output.status.code().expect("command exit code"),
        text(&output.stdout),
        text(&output.stderr),
    );
}

#[cfg(unix)]
#[tokio::test]
async fn doctor_passes_through_one_shot_stderr_and_failure() {
    let stderr = "Embedding credential could not be resolved.\n";
    let output = run_doctor_with_fixture("", stderr, 1).await;
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(text(&output.stderr), stderr);
}

#[tokio::test]
async fn switch_start_sends_selectors_and_explicit_nulls() {
    let daemon = MockDaemon::start(TOKEN).await;
    let operator = OperatorProgram::new();
    for (args, expected) in [
        (
            vec!["embeddings", "switch", "sample"],
            json!({"catalog_key": "sample", "provider": null, "api_base": null, "model": null}),
        ),
        (
            vec![
                "embeddings",
                "switch",
                "sample",
                "--provider",
                "vllm",
                "--api-base",
                "http://example.invalid/v1",
                "--model",
                "custom-model",
            ],
            json!({
                "catalog_key": "sample", "provider": "vllm",
                "api_base": "http://example.invalid/v1", "model": "custom-model"
            }),
        ),
    ] {
        daemon.enqueue(
            "POST",
            SWITCH_START,
            200,
            json!({"status": "running", "attempt": 1}),
        );
        let output = operator.run(daemon.url(), Some(TOKEN), &args).await;
        assert_exit(&output, 0);
        assert_eq!(
            text(&output.stdout),
            "{\n  \"attempt\": 1,\n  \"status\": \"running\"\n}\n"
        );
        assert!(output.stderr.is_empty());
        let requests = daemon.requests();
        let request = requests.last().expect("switch start request");
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, SWITCH_START);
        assert_eq!(request.body.as_ref(), Some(&expected));
    }
    assert_eq!(daemon.http_request_count(), 2);
}

#[tokio::test]
async fn switch_actions_use_their_own_method_and_send_no_body() {
    let daemon = MockDaemon::start(TOKEN).await;
    let operator = OperatorProgram::new();
    for (flag, method, path) in [
        ("--status", "GET", "/api/embeddings/switch/status"),
        ("--resume", "POST", "/api/embeddings/switch/resume"),
        ("--abort", "POST", "/api/embeddings/switch/abort"),
    ] {
        daemon.enqueue(method, path, 200, json!({"status": "idle"}));
        let output = operator
            .run(daemon.url(), Some(TOKEN), &["embeddings", "switch", flag])
            .await;
        assert_exit(&output, 0);
        assert_eq!(text(&output.stdout), "{\n  \"status\": \"idle\"\n}\n");
        assert!(output.stderr.is_empty());
        let requests = daemon.requests();
        let request = requests.last().expect("switch action request");
        assert_eq!(request.method, method);
        assert_eq!(request.target, path);
        assert!(request.body.is_none());
    }
    assert_eq!(daemon.http_request_count(), 3);
}

#[tokio::test]
async fn switch_rejects_multiple_actions_before_http() {
    let daemon = MockDaemon::start(TOKEN).await;
    let output = OperatorProgram::new()
        .run(
            daemon.url(),
            Some(TOKEN),
            &["embeddings", "switch", "--resume", "--abort"],
        )
        .await;
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    assert_eq!(
        text(&output.stderr),
        concat!(
            "Usage: gobby embeddings switch [OPTIONS] [CATALOG_KEY]\n",
            "Try 'gobby embeddings switch --help' for help.\n\n",
            "Error: Choose only one of --status, --resume, or --abort\n"
        )
    );
    assert_eq!(daemon.http_request_count(), 0);
}

#[tokio::test]
async fn switch_distinguishes_http_errors_from_a_failed_run() {
    let daemon = MockDaemon::start(TOKEN).await;
    let operator = OperatorProgram::new();
    let args = ["embeddings", "switch", "sample"];
    daemon.enqueue(
        "POST",
        SWITCH_START,
        409,
        json!({"detail": "switch is busy"}),
    );
    let refused = operator.run(daemon.url(), Some(TOKEN), &args).await;
    assert_exit(&refused, 1);
    assert!(refused.stdout.is_empty());
    assert_eq!(text(&refused.stderr), "Error: switch is busy\n");

    daemon.enqueue("POST", SWITCH_START, 200, json!({"status": "failed"}));
    let failed = operator.run(daemon.url(), Some(TOKEN), &args).await;
    assert_exit(&failed, 1);
    assert_eq!(text(&failed.stdout), "{\n  \"status\": \"failed\"\n}\n");
    assert!(failed.stderr.is_empty());
    assert_eq!(daemon.http_request_count(), 2);
}

#[tokio::test]
async fn switch_preserves_gateway_error_details() {
    let daemon = MockDaemon::start(TOKEN).await;
    let operator = OperatorProgram::new();
    for status in [502, 503] {
        daemon.enqueue(
            "GET",
            "/api/embeddings/switch/status",
            status,
            json!({"detail": {"status": "unavailable", "retry": true}}),
        );
        let output = operator
            .run(
                daemon.url(),
                Some(TOKEN),
                &["embeddings", "switch", "--status"],
            )
            .await;
        assert_exit(&output, 1);
        assert!(output.stdout.is_empty());
        assert_eq!(
            text(&output.stderr),
            "Error: {'status': 'unavailable', 'retry': True}\n"
        );
    }
    assert_eq!(daemon.http_request_count(), 2);
}

#[tokio::test]
async fn switch_prints_daemon_authentication_detail() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue(
        "GET",
        "/api/embeddings/switch/status",
        401,
        json!({"detail": "Daemon authentication failed"}),
    );
    let output = OperatorProgram::new()
        .run(
            daemon.url(),
            Some(TOKEN),
            &["embeddings", "switch", "--status"],
        )
        .await;
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(
        text(&output.stderr),
        "Error: Daemon authentication failed\n"
    );
    assert_eq!(daemon.http_request_count(), 1);
}

#[tokio::test]
async fn switch_preserves_empty_http_error_detail() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind empty response fixture");
    let url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let serve = async {
        let (stream, _) = listener.accept().await.expect("accept switch request");
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream
            .read_line(&mut line)
            .await
            .expect("read request line");
        assert_eq!(line, "GET /api/embeddings/switch/status HTTP/1.1\r\n");
        loop {
            line.clear();
            let count = stream.read_line(&mut line).await.expect("read header");
            assert!(count > 0, "request ended before the header terminator");
            if line == "\r\n" {
                break;
            }
        }
        stream
            .get_mut()
            .write_all(b"HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("write empty error response");
    };
    let operator = OperatorProgram::new();
    let run = operator.run(&url, Some(TOKEN), &["embeddings", "switch", "--status"]);
    tokio::pin!(run);
    let output = tokio::select! {
        biased;
        () = serve => run.await,
        output = &mut run => output,
    };
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(text(&output.stderr), "Error: \n");
}

#[tokio::test]
async fn switch_distinguishes_oversized_http_error_from_empty_detail() {
    let daemon = MockDaemon::start(TOKEN).await;
    let operator = OperatorProgram::new();
    for status in [409, 503] {
        daemon.enqueue(
            "GET",
            "/api/embeddings/switch/status",
            status,
            json!({"detail": "oversized response marker ".repeat(1024)}),
        );
        let output = operator
            .run(
                daemon.url(),
                Some(TOKEN),
                &["embeddings", "switch", "--status"],
            )
            .await;
        assert_exit(&output, 1);
        assert!(output.stdout.is_empty());
        assert_eq!(
            text(&output.stderr),
            "Error: daemon response exceeds the error body limit\n"
        );
    }
    assert_eq!(daemon.http_request_count(), 2);
}

#[tokio::test]
async fn switch_redacts_its_credential_from_http_errors() {
    let daemon = MockDaemon::start(TOKEN).await;
    let operator = OperatorProgram::new();
    let detail = format!("rejected credential {TOKEN}, try again\u{1b}[31m");
    for (status, reply) in [
        (401, json!({"detail": detail.as_str()})),
        (502, json!({"detail": {"message": detail.as_str()}})),
        (503, json!({"message": detail.as_str()})),
    ] {
        daemon.enqueue("GET", "/api/embeddings/switch/status", status, reply);
        let output = operator
            .run(
                daemon.url(),
                Some(TOKEN),
                &["embeddings", "switch", "--status"],
            )
            .await;
        assert_exit(&output, 1);
        assert!(output.stdout.is_empty());
        let stderr = text(&output.stderr);
        assert!(stderr.contains("rejected credential"));
        assert!(stderr.contains("[REDACTED]"));
        assert!(stderr.contains("try again"));
        assert!(!stderr.contains(TOKEN));
        assert!(!stderr.contains('\u{1b}'));
    }
    assert_eq!(daemon.http_request_count(), 3);
}

#[tokio::test]
async fn switch_preserves_python_output_for_3xx() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue(
        "GET",
        "/api/embeddings/switch/status",
        302,
        json!({"status": "redirect response"}),
    );
    let output = OperatorProgram::new()
        .run(
            daemon.url(),
            Some(TOKEN),
            &["embeddings", "switch", "--status"],
        )
        .await;
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        "{\n  \"status\": \"redirect response\"\n}\n"
    );
    assert!(output.stderr.is_empty());
    assert_eq!(daemon.http_request_count(), 1);
}
