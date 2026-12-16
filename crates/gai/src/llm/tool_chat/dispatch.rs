//! Shared candidate dispatch for dormant tool-chat styles.

use std::future::Future;
use std::time::Duration;

use gobby_core::ai_types::AiError;

/// Tries candidates in order under one request-wide timeout.
pub async fn run_tool_chat_candidates<I, F, Fut, T>(
    _candidates: I,
    _timeout: Duration,
    _attempt: F,
) -> Result<T, AiError>
where
    I: IntoIterator,
    F: FnMut(I::Item) -> Fut,
    Fut: Future<Output = Result<T, AiError>>,
{
    Err(AiError::CapabilityUnavailable {
        capability: "tool_chat".into(),
        message: "tool chat candidate dispatch is unavailable".into(),
    })
}
