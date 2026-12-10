use std::future::ready;

use super::{GenerationError, is_transient_error, retry};

fn failed(message: &str) -> GenerationError {
    GenerationError::Failed(message.into())
}

#[test]
fn blank_content_is_not_transient() {
    assert!(!is_transient_error(&failed(
        "Claude returned blank content"
    )));
}

#[tokio::test]
async fn transient_then_success() {
    let mut calls = 0;
    let mut delays = Vec::new();
    let result = retry(
        || {
            calls += 1;
            ready(if calls == 1 {
                Err(failed("temporary provider failure"))
            } else {
                Ok("result")
            })
        },
        |index| {
            delays.push(index);
            ready(())
        },
    )
    .await;
    assert_eq!(result, Ok("result"));
    assert_eq!(calls, 2);
    assert_eq!(delays, [0]);
}

#[tokio::test]
async fn permanent_error_is_not_retried() {
    let mut calls = 0;
    let mut delays = Vec::new();
    let result = retry(
        || {
            calls += 1;
            ready(Err::<(), _>(failed("HTTP 401 from provider")))
        },
        |index| {
            delays.push(index);
            ready(())
        },
    )
    .await;
    assert_eq!(result, Err(failed("HTTP 401 from provider")));
    assert_eq!(calls, 1);
    assert!(delays.is_empty());
}

#[tokio::test]
async fn three_transient_errors_return_the_last_error() {
    let mut calls = 0;
    let mut delays = Vec::new();
    let result = retry(
        || {
            calls += 1;
            ready(Err::<(), _>(failed(&format!("temporary failure {calls}"))))
        },
        |index| {
            delays.push(index);
            ready(())
        },
    )
    .await;
    assert_eq!(result, Err(failed("temporary failure 3")));
    assert_eq!(calls, 3);
    assert_eq!(delays, [0, 1]);
}

#[test]
fn permanent_error_text_is_classified_case_insensitively() {
    for message in [
        "HTTP 401 from provider",
        "HTTP 403 from provider",
        "HTTP 404 from provider",
        "INVALID_API_KEY",
        "invalid api key",
        "Authentication failed",
        "UNAUTHORIZED",
        "invalid_request",
        "invalid request",
        "Permission denied",
        "not_found",
        "Text generation cancelled",
    ] {
        assert!(!is_transient_error(&failed(message)), "{message}");
    }
    assert!(!is_transient_error(&GenerationError::Rejected(
        "invalid input".into()
    )));
    assert!(is_transient_error(&failed("temporary provider failure")));
    assert!(is_transient_error(&failed("temporary failure 1401")));
}
