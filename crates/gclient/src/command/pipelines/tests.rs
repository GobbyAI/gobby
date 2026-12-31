use std::time::Duration;

use reqwest::Method;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::TcpListener;

use super::operator::{OperatorClient, OperatorOutput};

// Exercise the existing operator transport and error projection before the
// pipeline-specific submission handler is available.
async fn submit_run(client: &OperatorClient, body: &Value, deadline: Duration) -> OperatorOutput {
    match client
        .request_with_deadline(
            Method::POST,
            &["api", "pipelines", "run"],
            &[],
            None,
            Some(body),
            deadline,
        )
        .await
    {
        Ok(_) => OperatorOutput::default(),
        Err(error) => OperatorOutput::from_error(error),
    }
}

#[tokio::test]
async fn accepted_run_timeout_reports_progress_after_one_post() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("isolated daemon listener");
    let url = format!("http://{}", listener.local_addr().expect("bound port"));
    let client = OperatorClient::new(&url, Some("synthetic-operator")).expect("client");
    let body = json!({"name": "synthetic-daemon-only", "project_id": "", "inputs": {}});
    let (seen, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let daemon = tokio::spawn(async move {
        let mut pending_replies = Vec::new();
        loop {
            let (stream, _) = listener.accept().await.expect("accept request");
            let mut stream = BufReader::new(stream);
            let mut request = String::new();
            stream.read_line(&mut request).await.expect("request line");
            let mut length = 0;
            loop {
                let mut header = String::new();
                if stream.read_line(&mut header).await.expect("request header") == 0
                    || header == "\r\n"
                {
                    break;
                }
                if let Some((_, value)) = header
                    .split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                {
                    length = value.trim().parse().expect("content length");
                }
            }
            let mut payload = vec![0; length];
            stream.read_exact(&mut payload).await.expect("request body");
            seen.send((request, payload)).expect("record accepted request");
            // Keep the connection open without sending a response.
            pending_replies.push(stream);
        }
    });

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        submit_run(&client, &body, Duration::from_secs(1)),
    )
    .await;
    daemon.abort();
    assert!(
        daemon
            .await
            .expect_err("mock waits for another request")
            .is_cancelled()
    );
    let result = result.expect("submission honors the injected deadline");
    let (request, payload) = requests.try_recv().expect("daemon accepted one request");
    assert_eq!(request, "POST /api/pipelines/run HTTP/1.1\r\n");
    assert_eq!(
        serde_json::from_slice::<Value>(&payload).expect("JSON request"),
        body
    );
    assert!(requests.try_recv().is_err(), "run submission was retried");
    assert_eq!(result.exit, 0, "{}", result.stderr);
    assert!(
        result.stdout.contains("running in the daemon"),
        "{}",
        result.stdout
    );
    assert!(
        result.stdout.contains("gobby pipelines runs list"),
        "{}",
        result.stdout
    );
}
