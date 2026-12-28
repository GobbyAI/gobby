use super::*;
use std::time::Duration;

pub(super) fn stream_failure(content: &str) -> Option<TurnStreamError> {
    match content {
        "rate-limit failure" => Some(TurnStreamError::RateLimited),
        "auth failure" => Some(TurnStreamError::Auth),
        "timeout failure" => Some(TurnStreamError::Timeout),
        "connection failure" => Some(TurnStreamError::Connection),
        "internal failure" => Some(TurnStreamError::Internal),
        _ => None,
    }
}

#[tokio::test]
async fn typed_failures_end_the_request_with_exact_fixed_client_errors() {
    let cases = [
        (
            "rate-limit failure",
            "RATE_LIMITED",
            "Rate limited by Claude API. Please wait and try again.",
        ),
        (
            "auth failure",
            "AUTH_ERROR",
            "Authentication error with Claude API.",
        ),
        (
            "timeout failure",
            "TIMEOUT",
            "Request timed out. Please try again.",
        ),
        (
            "connection failure",
            "CONNECTION_ERROR",
            "Connection to Claude API failed. Please try again.",
        ),
        (
            "internal failure",
            "INTERNAL_ERROR",
            "An error occurred. Check daemon logs for details.",
        ),
    ];

    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (content, code, error) in cases {
        let runtime = ChatRuntime::default().with_turn_host(Arc::new(FakeHost::default()));
        let (connection, output) = scoped_connection(PROJECT, Some(SESSION));
        dispatch(&runtime, &connection, turn("terminal", content)).await;
        observed.push(wait_for_terminal(&output).await);
        expected.push(json!({
            "type": "chat_error", "request_id": "terminal", "conversation_id": "shared",
            "message_id": MESSAGE_ID, "error": error, "code": code,
        }));
    }
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn startup_failure_has_fixed_text_and_no_provider_details() {
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host.clone());
    let (connection, output) = scoped_connection(PROJECT, Some(SESSION));
    dispatch(&runtime, &connection, turn("startup", "startup failure")).await;
    let error = wait_for_terminal(&output).await;
    assert_eq!(error["type"], "chat_error");
    assert_eq!(error["request_id"], "startup");
    assert_eq!(error["conversation_id"], "shared");
    assert_eq!(error["code"], "INTERNAL_ERROR");
    assert_eq!(
        error["error"],
        "Failed to start chat session. Please try again."
    );
    assert!(error.get("error_detail").is_none());
}

pub(super) async fn wait_for_terminal(output: &Output) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let notified = output.1.notified();
            if let Some(frame) = output.take().into_iter().find(|frame| {
                matches!(frame["type"].as_str(), Some("error" | "chat_error"))
                    || frame["done"] == true
            }) {
                return frame;
            }
            notified.await;
        }
    })
    .await
    .expect("terminal reply")
}
