use std::future::pending;
use std::net::Ipv4Addr;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{clear_protected_runs, clear_with_probe};
use crate::command::operator::probe::Probe;
use crate::command::operator::OperatorClient;

async fn serve(response: Option<(&'static str, &'static str)>) -> (OperatorClient, JoinHandle<()>) {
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

#[tokio::test]
async fn only_an_empty_list_admits_a_running_daemon() {
    let cases = [
        (("401 Unauthorized", ""), false),
        (
            (
                "500 Internal Server Error",
                r#"{"detail":"private-fixture"}"#,
            ),
            false,
        ),
        (("503 Service Unavailable", "malformed"), false),
        (("200 OK", "oops"), false),
        (("200 OK", r#"{"runs":[42]}"#), false),
        (("200 OK", r#"{"runs":[]}"#), true),
    ];
    for force in [false, true] {
        for (response, allowed) in cases {
            let (client, server) = serve(Some(response)).await;
            let mut output = Vec::new();
            let actual = clear_protected_runs(&client, force, false, |line, error| {
                output.push((line.to_owned(), error));
            })
            .await;
            assert_eq!(actual, allowed, "response={response:?}, force={force}");
            server.await.expect("fixture completed");
            assert!(output
                .iter()
                .all(|(line, _)| !line.contains("private-fixture")));
        }
    }

    for force in [false, true] {
        let (client, server) = serve(None).await;
        let result = tokio::time::timeout(
            Duration::from_secs(6),
            clear_protected_runs(&client, force, false, |_, _| {}),
        )
        .await;
        server.abort();
        assert!(!result.expect("probe should finish within its own deadline"));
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
        for force in [false, true] {
            let (client, server) = serve(Some(("503 Service Unavailable", body))).await;
            let mut output = Vec::new();
            assert!(
                !clear_protected_runs(&client, force, false, |line, error| {
                    output.push((line.to_owned(), error));
                })
                .await
            );
            server.await.expect("fixture completed");
            let (line, error) = output.last().expect("typed 503 refusal");
            assert!(*error);
            assert!(line.contains("503") && line.contains("was not stopped"));
        }
    }
}

fn answered(runs: Value) -> Probe {
    Probe::Answered {
        status: StatusCode::OK,
        body: Some(json!({"runs": runs})),
    }
}

fn active_run() -> Value {
    json!([{
        "job_name": "fixture maintenance",
        "elapsed_seconds": 3_725.25,
        "remaining_seconds": 12_475.75
    }])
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
