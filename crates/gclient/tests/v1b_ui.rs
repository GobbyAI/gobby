use std::process::Output;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

use super::config_verb::OperatorProgram;
use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;

const OPERATOR: &str = "ui-test-operator";
const MANAGED: &str = "ui-test-managed";
const MINT_PATH: &str = "/api/auth/sign-in-link";
const REFUSAL: &[u8] = b"Error: Sign-in link refused; use an operator or live managed credential\n";

async fn sign_in(daemon_url: &str, managed_token: Option<&str>) -> Output {
    let home = tempfile::tempdir().expect("temporary operator home");
    let executable = home
        .path()
        .join(format!("gobby{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &executable).expect("copy operator binary");
    std::fs::write(
        home.path().join("bootstrap.yaml"),
        format!("api_key: {OPERATOR}\n"),
    )
    .expect("write synthetic bootstrap");
    let mut command = Command::new(executable);
    command
        .args(["ui", "sign-in-link"])
        .current_dir(home.path())
        .env_clear()
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_NATIVE_BIN_DIR", home.path().join("bin"))
        .env("GOBBY_DAEMON_URL", daemon_url)
        .kill_on_drop(true);
    if let Some(token) = managed_token {
        command.env("GOBBY_AGENT_API_TOKEN", token);
        command.env("GOBBY_SESSION_ID", "e3bd98e9-65ee-4246-92f0-44ed939a6126");
    }
    command.output().await.expect("run sign-in-link")
}

fn assert_refused(output: Output) {
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, REFUSAL);
}

#[tokio::test]
async fn help_and_usage_replay_without_http() {
    let daemon = MockDaemon::start(OPERATOR).await;
    let program = OperatorProgram::new();
    for name in ["help", "unknown_subcommand", "sign_in_link_unknown_option"] {
        let golden = CliGolden::load(&format!("cli_v1b_ui_{name}")).expect("UI CLI golden");
        let argv: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
        let output = program.run(daemon.url(), Some(OPERATOR), &argv).await;
        golden.assert_output(
            output.status.code().expect("normal exit"),
            std::str::from_utf8(&output.stdout).expect("stdout is UTF-8"),
            std::str::from_utf8(&output.stderr).expect("stderr is UTF-8"),
        );
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn sign_in_prints_only_the_link_for_operator_and_managed_credentials() {
    for (expected_token, managed_token) in [(OPERATOR, None), (MANAGED, Some(MANAGED))] {
        let daemon = MockDaemon::start(expected_token).await;
        let link = format!("{}/api/auth/sign-in?token=synthetic-one-use", daemon.url());
        daemon.enqueue(
            "POST",
            MINT_PATH,
            200,
            json!({"url": link, "expires_in": 120}),
        );
        let output = sign_in(daemon.url(), managed_token).await;
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, format!("{link}\n").as_bytes());
        let requests = daemon.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].target, MINT_PATH);
        assert!(requests[0].body.is_none());
    }
}

#[tokio::test]
async fn sign_in_refuses_bad_status_and_unsafe_or_missing_url_without_reply_details() {
    for (status, body) in [
        (
            401,
            json!({"url": "synthetic-secret", "error": "synthetic-secret"}),
        ),
        (403, json!({"error": "synthetic-secret"})),
        (
            201,
            json!({"url": "http://localhost/api/auth/sign-in?token=synthetic-secret"}),
        ),
        (200, json!({"error": "synthetic-secret"})),
        (200, json!({"url": 42})),
        (
            200,
            json!({"url": "http://localhost/api/auth/sign-in?token=synthetic\u{1b}[0m"}),
        ),
    ] {
        let daemon = MockDaemon::start(OPERATOR).await;
        daemon.enqueue("POST", MINT_PATH, status, body);
        assert_refused(sign_in(daemon.url(), None).await);
        assert_eq!(daemon.requests().len(), 1);
    }
}

#[tokio::test]
async fn sign_in_does_not_follow_redirect_to_another_listener() {
    let source = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mint listener");
    let destination = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("redirect listener");
    let source_url = format!("http://{}", source.local_addr().expect("source address"));
    let location = format!(
        "http://{}/elsewhere",
        destination.local_addr().expect("redirect address")
    );
    let serve = tokio::spawn(async move {
        let (stream, _) = source.accept().await.expect("accept mint request");
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream
            .read_line(&mut line)
            .await
            .expect("read request line");
        assert_eq!(line.trim_end(), format!("POST {MINT_PATH} HTTP/1.1"));
        loop {
            line.clear();
            let bytes = stream.read_line(&mut line).await.expect("read header");
            assert_ne!(bytes, 0, "mint request closed before the header terminator");
            if line == "\r\n" {
                break;
            }
        }
        let reply = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream
            .get_mut()
            .write_all(reply.as_bytes())
            .await
            .expect("send redirect");
    });
    tokio::select! {
        biased;
        _ = destination.accept() => panic!("sign-in request reached the redirect listener"),
        output = sign_in(&source_url, None) => assert_refused(output),
    }
    tokio::time::timeout(Duration::from_secs(2), serve)
        .await
        .expect("mint request reached the source listener")
        .expect("serve one mint request");
}
