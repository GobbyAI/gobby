//! `gobby hooks list` and `gobby hooks test` against Python's recorded answers.
//!
//! Expected text comes from the REC-CLI goldens and from `fixtures/hooks/python_vectors.json`,
//! which runs Python's real click commands in-process with a fake daemon client. Every daemon
//! here is a local one-shot responder; nothing reaches a live daemon.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::run;
use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator::{OperatorClient, OperatorOutput};

const VECTORS: &str = include_str!("fixtures/hooks/python_vectors.json");
const MAX_ERROR_BODY: usize = 16 * 1024;

fn cases() -> Vec<Value> {
    let vectors: Value = serde_json::from_str(VECTORS).expect("python vectors");
    vectors["cases"].as_array().expect("cases").clone()
}

fn argv(case: &Value) -> Vec<String> {
    case["argv"]
        .as_array()
        .expect("argv")
        .iter()
        .map(|word| word.as_str().expect("argv word").to_owned())
        .collect()
}

/// The cases that reached the daemon with a reply from a healthy daemon.
fn sent_cases() -> Vec<Value> {
    cases()
        .into_iter()
        .filter(|case| {
            case["healthy"] == true && !case["sent"].as_array().expect("sent").is_empty()
        })
        .collect()
}

/// The cases that never reached the daemon (help, list and usage errors).
fn local_cases() -> Vec<Value> {
    cases()
        .into_iter()
        .filter(|case| case["healthy"] == true && case["sent"].as_array().expect("sent").is_empty())
        .collect()
}

/// What the one-shot responder saw.
#[derive(Debug, Default)]
pub(super) struct Seen {
    pub(super) request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// A daemon that answers one request with `status` and the raw `body`, recording the request.
pub(super) struct OneShot {
    pub(super) url: String,
    seen: Arc<Mutex<Option<Seen>>>,
}

impl OneShot {
    pub(super) async fn start(status: u16, body: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let seen = Arc::new(Mutex::new(None));
        let record = Arc::clone(&seen);
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let head_end = loop {
                let read = stream.read(&mut chunk).await.expect("read request");
                if read == 0 {
                    return;
                }
                bytes.extend_from_slice(&chunk[..read]);
                if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break end;
                }
            };
            let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
            let mut lines = head.split("\r\n");
            let request_line = lines.next().unwrap_or_default().to_owned();
            let headers: Vec<(String, String)> = lines
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
                .collect();
            let length = headers
                .iter()
                .find(|(name, _)| name == "content-length")
                .map_or(0, |(_, value)| {
                    value.parse::<usize>().expect("content length")
                });
            let mut body_bytes = bytes[head_end + 4..].to_vec();
            while body_bytes.len() < length {
                let read = stream.read(&mut chunk).await.expect("read body");
                if read == 0 {
                    break;
                }
                body_bytes.extend_from_slice(&chunk[..read]);
            }
            *record.lock().expect("seen") = Some(Seen {
                request_line,
                headers,
                body: body_bytes,
            });
            let reply = format!(
                "HTTP/1.1 {status} Reply\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
        Self { url, seen }
    }

    pub(super) fn take(&self) -> Option<Seen> {
        self.seen.lock().expect("seen").take()
    }
}

async fn run_against(url: &str, arguments: &[String]) -> OperatorOutput {
    let client = OperatorClient::new(url, Some("operator")).expect("operator client");
    let cwd = tempfile::tempdir().expect("isolated cwd");
    run(arguments, cwd.path(), &client).await
}

/// A loopback address with nothing listening.
pub(super) async fn closed_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    drop(listener);
    url
}

/// Exit, stdout and stderr, in the order a recorded golden lists them.
pub(super) fn outcome(output: &OperatorOutput) -> (i32, &str, &str) {
    (output.exit, &output.stdout, &output.stderr)
}

pub(super) fn recorded(golden: &CliGolden) -> (i32, &str, &str) {
    (
        golden.response.exit,
        &golden.response.stdout,
        &golden.response.stderr,
    )
}

fn expected(case: &Value) -> (i32, &str, &str) {
    let exit = i32::try_from(case["exit"].as_i64().expect("exit")).expect("exit fits i32");
    (
        exit,
        case["stdout"].as_str().expect("stdout"),
        case["stderr"].as_str().expect("stderr"),
    )
}

#[track_caller]
fn assert_matches(case: &Value, output: &OperatorOutput) {
    assert_eq!(
        outcome(output),
        expected(case),
        "argv {:?} reply {}",
        case["argv"],
        case["reply"]
    );
}

async fn replay_golden(name: &str, reply: Option<(u16, &str)>) -> (CliGolden, OperatorOutput) {
    let golden = CliGolden::load(name).expect("recorded hooks case");
    let arguments = golden.invocation.argv[1..].to_vec();
    let url = match reply {
        Some((status, body)) => OneShot::start(status, body.to_owned()).await.url,
        None => closed_url().await,
    };
    let output = run_against(&url, &arguments).await;
    (golden, output)
}

#[tokio::test]
async fn list_text_matches_the_golden() {
    let (golden, output) = replay_golden("cli_v5a_hooks_list", None).await;
    assert_eq!(outcome(&output), recorded(&golden));
}

#[tokio::test]
async fn list_json_matches_python() {
    let case = local_cases()
        .into_iter()
        .find(|case| argv(case) == ["list", "--json"])
        .expect("list --json vector");
    let output = run_against(&closed_url().await, &argv(&case)).await;
    assert_eq!(outcome(&output), expected(&case));
}

#[tokio::test]
async fn usage_errors_match_python() {
    let (golden, output) = replay_golden("cli_v5a_hooks_list_unknown_option", None).await;
    assert_eq!(outcome(&output), recorded(&golden));
    let url = closed_url().await;
    let failures: Vec<Value> = local_cases()
        .into_iter()
        .filter(|case| case["exit"] != 0)
        .collect();
    assert_eq!(failures.len(), 10, "usage vectors");
    for case in failures {
        let output = run_against(&url, &argv(&case)).await;
        assert_matches(&case, &output);
    }
}

#[tokio::test]
async fn help_texts_match_python() {
    let url = closed_url().await;
    let helps: Vec<Value> = local_cases()
        .into_iter()
        .filter(|case| argv(case).last().map(String::as_str) == Some("--help"))
        .collect();
    assert_eq!(helps.len(), 3, "help vectors");
    for case in helps {
        let output = run_against(&url, &argv(&case)).await;
        assert_matches(&case, &output);
    }
}

#[tokio::test]
async fn test_posts_pythons_payload() {
    for case in sent_cases() {
        let reply = case["reply"].as_str().expect("reply").to_owned();
        let status = u16::try_from(case["status"].as_u64().expect("status")).expect("status");
        let daemon = OneShot::start(status, reply).await;
        let _ = run_against(&daemon.url, &argv(&case)).await;
        let label = format!("argv {:?}", case["argv"]);
        let seen = daemon
            .take()
            .unwrap_or_else(|| panic!("no request: {label}"));
        assert_eq!(
            seen.request_line, "POST /api/hooks/execute HTTP/1.1",
            "{label}"
        );
        assert!(
            seen.headers
                .iter()
                .any(|(name, value)| name == "authorization" && value == "Bearer operator"),
            "operator bearer: {label}"
        );
        let mut body: Value = serde_json::from_slice(&seen.body).expect("JSON body");
        let enqueued = body
            .as_object_mut()
            .expect("object body")
            .remove("enqueued_at")
            .expect("enqueued_at");
        let enqueued = enqueued.as_str().expect("enqueued_at text");
        assert!(
            chrono::NaiveDateTime::parse_from_str(enqueued, "%Y-%m-%dT%H:%M:%SZ").is_ok(),
            "enqueued_at {enqueued}: {label}"
        );
        assert_eq!(body, case["sent"][0]["body"], "payload: {label}");
        let input = &body["input_data"];
        assert!(input.get("machine_id").is_none(), "no machine_id: {label}");
        assert!(input.get("os").is_none(), "no os: {label}");
    }
}

#[tokio::test]
async fn test_renders_replies_like_python() {
    let rendered: Vec<Value> = sent_cases()
        .into_iter()
        .filter(|case| case["status"] == 200)
        .collect();
    assert_eq!(rendered.len(), 37, "reply vectors");
    for case in rendered {
        let daemon = OneShot::start(200, case["reply"].as_str().expect("reply").to_owned()).await;
        let output = run_against(&daemon.url, &argv(&case)).await;
        assert_matches(&case, &output);
    }
}

#[tokio::test]
async fn test_refusals_match_python() {
    for name in ["cli_v5a_hooks_test", "cli_v5a_hooks_test_unknown_event"] {
        let (golden, output) =
            replay_golden(name, Some((403, r#"{"code":"hook_machine_mismatch"}"#))).await;
        assert_eq!(outcome(&output), recorded(&golden), "{name}");
    }
    let refusals: Vec<Value> = sent_cases()
        .into_iter()
        .filter(|case| case["status"] != 200)
        .collect();
    assert_eq!(refusals.len(), 5, "refusal vectors");
    for case in refusals {
        let status = u16::try_from(case["status"].as_u64().expect("status")).expect("status");
        let daemon =
            OneShot::start(status, case["reply"].as_str().expect("reply").to_owned()).await;
        let output = run_against(&daemon.url, &argv(&case)).await;
        assert_matches(&case, &output);
    }
    // The shared client drops a refusal body over its bound, a cap Python lacks.
    let daemon = OneShot::start(403, "a".repeat(MAX_ERROR_BODY + 1)).await;
    let output = run_against(&daemon.url, &["test".into(), "notification".into()]).await;
    assert_eq!(
        output,
        OperatorOutput {
            exit: 1,
            stdout: String::new(),
            stderr: "Error: HTTP 403\nFailed to execute test hook\n".into(),
        }
    );
}

#[tokio::test]
async fn daemon_down_prints_pythons_not_running_text() {
    let case = cases()
        .into_iter()
        .find(|case| case["healthy"] == false)
        .expect("daemon-down vector");
    let output = run_against(&closed_url().await, &argv(&case)).await;
    assert_eq!(outcome(&output), expected(&case));
}

/// Every 5xx shows its status alone, even with a body. Python prints the body; this is a
/// deliberate difference. A 4xx body still prints as Python prints it.
#[tokio::test]
async fn test_5xx_with_body_shows_status_only() {
    const DETAIL: &str = "synthetic-5xx-detail-must-not-appear";
    let arguments: Vec<String> = vec!["test".into(), "notification".into()];
    for status in [500_u16, 503] {
        let daemon = OneShot::start(status, DETAIL.into()).await;
        let output = run_against(&daemon.url, &arguments).await;
        assert_eq!(
            output,
            OperatorOutput {
                exit: 1,
                stdout: String::new(),
                stderr: format!("Error: HTTP {status}\nFailed to execute test hook\n"),
            },
            "status {status}"
        );
        assert!(
            !output.stderr.contains(DETAIL),
            "status {status} leaks its body"
        );
    }
    let daemon = OneShot::start(404, "synthetic-4xx-detail".into()).await;
    let output = run_against(&daemon.url, &arguments).await;
    assert_eq!(
        output.stderr,
        "Error: synthetic-4xx-detail\nFailed to execute test hook\n"
    );
}
