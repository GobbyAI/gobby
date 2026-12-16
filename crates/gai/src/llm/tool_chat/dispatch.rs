//! Shared candidate dispatch for dormant tool-chat styles.

use std::future::Future;
use std::time::Duration;

use gobby_core::ai_types::AiError;
use tokio::time::{Instant, timeout_at};

/// Tries candidates in order under one request-wide timeout.
/// Only capability unavailability advances to the next candidate. Candidate
/// iteration and dispatch must be nonblocking. Attempts own their cleanup when
/// their future is dropped on timeout or cancellation.
pub async fn run_tool_chat_candidates<I, F, Fut, T>(
    candidates: I,
    timeout: Duration,
    mut attempt: F,
) -> Result<T, AiError>
where
    I: IntoIterator,
    F: FnMut(I::Item) -> Fut,
    Fut: Future<Output = Result<T, AiError>>,
{
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| AiError::ParseFailure {
            source: "tool_chat timeout is outside the supported clock range".into(),
        })?;
    let mut unavailable = Vec::new();
    for candidate in candidates {
        if Instant::now() >= deadline {
            return Err(deadline_expired());
        }
        let result = timeout_at(deadline, attempt(candidate))
            .await
            .map_err(|_| deadline_expired())?;
        if Instant::now() >= deadline {
            return Err(deadline_expired());
        }
        match result {
            Err(AiError::CapabilityUnavailable { message, .. }) => unavailable.push(message),
            result => return result,
        }
    }

    let message = if unavailable.is_empty() {
        "No tool_chat candidates were supplied".into()
    } else {
        format!(
            "All tool_chat candidates unavailable: {}",
            unavailable.join("; ")
        )
    };
    Err(AiError::CapabilityUnavailable {
        capability: "tool_chat".into(),
        message,
    })
}

fn deadline_expired() -> AiError {
    AiError::TransportFailure {
        status: None,
        body: None,
        source: "tool_chat request deadline expired".into(),
        timeout: true,
    }
}
