use std::future::pending;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{clear_protected_runs, clear_proved_runs, clear_with_probe};
use crate::command::operator::probe::Probe;
use crate::command::operator::OperatorClient;

pub(in crate::command) async fn serve(
    response: Option<(&'static str, &'static str)>,
) -> (OperatorClient, JoinHandle<()>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind fixture listener");
    let client = OperatorClient::new(
        &format!("http://{}", listener.local_addr().expect("fixture address")),
        Some("fixture-local-token"),
    )
    .expect("fixture client");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept fixture request");
        let mut reader = BufReader::new(&mut stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read request");
        assert_eq!(line, "GET /api/admin/cron/protected-runs HTTP/1.1\r\n");
        loop {
            line.clear();
            let count = reader.read_line(&mut line).await.expect("read headers");
            assert_ne!(count, 0, "request headers ended early");
            if line == "\r\n" {
                break;
            }
        }
        if let Some((status, body)) = response {
            let message = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(message.as_bytes())
                .await
                .expect("send fixture response");
        } else {
            pending::<()>().await;
        }
    });
    (client, server)
}

/// Answers of a running daemon that do not say which protected runs are active.
/// `None` never answers.
const UNREADABLE: [Option<(&str, &str)>; 8] = [
    Some(("401 Unauthorized", "")),
    Some((
        "500 Internal Server Error",
        r#"{"detail":"private-fixture"}"#,
    )),
    Some(("503 Service Unavailable", "malformed")),
    Some((
        "503 Service Unavailable",
        r#"{"backend":{"admission":{"state":"unbound","opened_worker_live":false}}}"#,
    )),
    Some((
        "503 Service Unavailable",
        r#"{"backend":{"admission":{"state":"sealed","opened_worker_live":false}}}"#,
    )),
    Some(("200 OK", "oops")),
    Some(("200 OK", r#"{"runs":[42]}"#)),
    None,
];

async fn check(
    response: Option<(&'static str, &'static str)>,
    force: bool,
    wait: bool,
) -> (bool, Vec<(String, bool)>) {
    let (client, server) = serve(response).await;
    let mut output = Vec::new();
    let admitted = tokio::time::timeout(
        Duration::from_secs(6),
        clear_protected_runs(&client, force, wait, |line, error| {
            output.push((line.to_owned(), error));
        }),
    )
    .await
    .expect("the check should finish within its own deadline");
    if response.is_some() {
        server.await.expect("fixture completed");
    } else {
        server.abort();
    }
    assert!(output
        .iter()
        .all(|(line, _)| !line.contains("private-fixture")));
    (admitted, output)
}

fn assert_refused(output: &[(String, bool)], case: &str) {
    let (line, error) = output.last().expect("a refusal message");
    assert!(*error && line.contains("was not stopped"), "{case}: {line}");
}

#[tokio::test]
async fn force_passes_an_unreadable_list_and_says_so() {
    for response in UNREADABLE {
        let (admitted, output) = check(response, true, false).await;
        assert!(admitted, "{response:?}: {output:?}");
        let [(line, error)] = output.as_slice() else {
            panic!("{response:?}: expected one message, got {output:?}");
        };
        assert!(!error, "{response:?}");
        assert!(
            line.starts_with("The daemon's protected-run answer is unknown (")
                && line.ends_with("); proceeding without knowing whether a cron run is active"),
            "{response:?}: {line}"
        );
    }
}

#[tokio::test]
async fn wait_refuses_an_unreadable_list() {
    for response in UNREADABLE {
        let (admitted, output) = check(response, false, true).await;
        assert!(!admitted, "{response:?}: {output:?}");
        assert_refused(&output, &format!("{response:?}"));
    }
}

#[tokio::test(start_paused = true)]
async fn wait_refuses_a_list_that_becomes_unreadable() {
    let mut probes = [
        answered(active_run()),
        Ok(Probe::Answered {
            status: StatusCode::OK,
            body: None,
        }),
    ]
    .into_iter();
    let mut output = Vec::new();
    assert!(
        !clear_with_probe(
            async |_| probes.next().expect("two protected-run probes"),
            false,
            true,
            |line, error| output.push((line.to_owned(), error)),
        )
        .await
    );
    assert_refused(&output, "second answer");
}

#[tokio::test]
async fn only_an_empty_list_admits_a_running_daemon() {
    for response in UNREADABLE {
        let (admitted, output) = check(response, false, false).await;
        assert!(!admitted, "{response:?}: {output:?}");
        assert_refused(&output, &format!("{response:?}"));
    }
    for force in [false, true] {
        let (admitted, output) = check(Some(("200 OK", r#"{"runs":[]}"#)), force, false).await;
        assert!(admitted && output.is_empty(), "force={force}: {output:?}");
    }

    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind unused port");
    let address = closed.local_addr().expect("unused address");
    drop(closed);
    let client = OperatorClient::new(&format!("http://{address}"), None).expect("fixture client");
    assert!(clear_protected_runs(&client, false, false, |_, _| {}).await);
}

#[tokio::test]
async fn a_gated_worker_report_does_not_prove_native_runs_are_clear() {
    for body in [
        r#"{"backend":{"admission":{"state":"unbound","opened_worker_live":false}}}"#,
        r#"{"backend":{"admission":{"state":"sealed","opened_worker_live":false}}}"#,
    ] {
        let (admitted, output) = check(Some(("503 Service Unavailable", body)), false, false).await;
        assert!(!admitted, "{output:?}");
        assert_refused(&output, body);
        assert!(output
            .last()
            .is_some_and(|(line, _)| line.contains("HTTP 503")));
    }
}

fn answered(runs: Value) -> Result<Probe, String> {
    Ok(Probe::Answered {
        status: StatusCode::OK,
        body: Some(json!({"runs": runs})),
    })
}

fn active_run() -> Value {
    json!([{
        "job_name": "fixture maintenance",
        "elapsed_seconds": 3_725.25,
        "remaining_seconds": 12_475.75
    }])
}

#[tokio::test]
async fn a_change_between_two_polls_sends_no_second_request() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind fixture listener");
    let client = OperatorClient::new(
        &format!("http://{}", listener.local_addr().expect("fixture address")),
        Some("fixture-local-token"),
    )
    .expect("fixture client");
    let connections = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&connections);
    // The listener stays open, so a second poll would be counted.
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.expect("accept fixture request");
            seen.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            while line != "\r\n" {
                line.clear();
                let count = reader.read_line(&mut line).await.expect("read headers");
                assert_ne!(count, 0, "request headers ended early");
            }
            let body = json!({"runs": active_run()}).to_string();
            let message = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(message.as_bytes())
                .await
                .expect("send fixture response");
        }
    });
    let mut proofs = [Ok(()), Err("the daemon identity changed".to_owned())].into_iter();
    let mut output = Vec::new();
    let admitted = clear_proved_runs(
        &client,
        async || proofs.next().expect("two proofs"),
        false,
        true,
        |line, error| {
            // The first answer is in, so only the poll interval is left to skip.
            if line.starts_with("Waiting for") {
                tokio::time::pause();
            }
            output.push((line.to_owned(), error));
        },
    )
    .await;
    server.abort();
    assert!(!admitted, "{output:?}");
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    assert!(
        output
            .last()
            .is_some_and(|(line, error)| *error && line.contains("identity changed")),
        "{output:?}"
    );
}

#[tokio::test]
async fn active_runs_refuse_by_default_and_escape_terminal_text() {
    let mut messages = Vec::new();
    assert!(
        !clear_with_probe(
            async |_| answered(json!([{"job_name": "fixture\u{1b}[31m"}])),
            false,
            false,
            |line, error| messages.push((line.to_owned(), error)),
        )
        .await
    );
    assert_eq!(messages.len(), 2);
    assert!(messages[0]
        .0
        .starts_with("Protected cron run active: fixture"));
    assert!(!messages[0].0.contains('\u{1b}'));
    assert!(messages.iter().all(|(_, error)| *error));
}

#[tokio::test(start_paused = true)]
async fn wait_and_force_match_python() {
    let mut forced = Vec::new();
    assert!(
        clear_with_probe(
            async |_| answered(active_run()),
            true,
            false,
            |line, error| {
                forced.push((line.to_owned(), error));
            }
        )
        .await
    );
    assert_eq!(
        forced,
        [(
            "Interrupting protected cron run fixture maintenance (running 1h 2m 5s, at most 3h 27m 55s left); it resumes after the next start".to_owned(),
            false
        )]
    );

    let mut probes = [answered(active_run()), answered(json!([]))].into_iter();
    let mut waited = Vec::new();
    let started = Instant::now();
    assert!(
        clear_with_probe(
            async |_| probes.next().expect("two protected-run probes"),
            false,
            true,
            |line, error| waited.push((line.to_owned(), error)),
        )
        .await
    );
    assert_eq!(started.elapsed(), Duration::from_secs(15));
    assert_eq!(
        waited.last().map(|(line, error)| (line.as_str(), *error)),
        Some(("Protected cron run(s) finished", false))
    );

    let mut expired = Vec::new();
    let started = Instant::now();
    assert!(
        !clear_with_probe(
            async |_| answered(active_run()),
            false,
            true,
            |line, error| {
                expired.push((line.to_owned(), error));
            }
        )
        .await
    );
    assert_eq!(started.elapsed(), Duration::from_secs(600));
    let (line, error) = expired.last().expect("deadline refusal");
    assert!(*error && line.starts_with("Refusing to stop the daemon after waiting 10m;"));
}
