use std::future::Future;

use super::GenerationError;

fn is_transient_error(error: &GenerationError) -> bool {
    let GenerationError::Failed(message) = error else {
        return false;
    };
    !permanent_text(message)
        && !message.starts_with("claude CLI timed out after ")
        && !matches!(
            message.as_str(),
            "Text generation cancelled"
                | "No claude CLI executable available"
                | "Claude generation failed"
                | "Claude returned blank content"
                | "claude CLI terminated by signal 15"
                | "claude CLI input stage was not met"
        )
}

fn permanent_text(message: &str) -> bool {
    let message = message.to_lowercase();
    message
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|word| matches!(word, "401" | "403" | "404"))
        || [
            "invalid_api_key",
            "invalid_api key",
            "invalid api_key",
            "invalid api key",
            "authentication",
            "unauthorized",
            "invalid_request",
            "invalid request",
            "permission denied",
            "not_found",
        ]
        .iter()
        .any(|&pattern| message.contains(pattern))
}

pub(in crate::llm) trait RetryClass {
    fn transient(&self) -> bool;
}

impl RetryClass for GenerationError {
    fn transient(&self) -> bool {
        is_transient_error(self)
    }
}

/// Retain the existing masked error while classifying failure text in memory.
pub(in crate::llm) struct AttemptFailure {
    error: GenerationError,
    transient: bool,
}

impl From<GenerationError> for AttemptFailure {
    fn from(error: GenerationError) -> Self {
        Self {
            transient: is_transient_error(&error),
            error,
        }
    }
}

impl AttemptFailure {
    pub(in crate::llm) fn classify_text(mut self, text: &[u8]) -> Self {
        self.transient &= !permanent_text(&String::from_utf8_lossy(text));
        self
    }

    pub(in crate::llm) fn into_error(self) -> GenerationError {
        self.error
    }
}

impl RetryClass for AttemptFailure {
    fn transient(&self) -> bool {
        self.transient
    }
}

pub(in crate::llm) async fn retry<T, E, A, AF, B, BF>(
    mut attempt: A,
    mut backoff: B,
) -> Result<T, E>
where
    A: FnMut() -> AF,
    AF: Future<Output = Result<T, E>>,
    B: FnMut(usize) -> BF,
    BF: Future<Output = ()>,
    E: RetryClass,
{
    for index in 0..2 {
        match attempt().await {
            Err(error) if error.transient() => backoff(index).await,
            result => return result,
        }
    }
    attempt().await
}

#[cfg(test)]
mod tests;
