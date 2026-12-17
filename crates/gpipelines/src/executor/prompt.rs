//! The `prompt` step handler and its LLM seam.
//!
//! Mirrors `execute_prompt_step` (`src/gobby/workflows/pipeline/handlers.py:202-221`).

use serde_json::{Value, json};

use super::host::{BoxFuture, ExecError};

/// The caller name every prompt step passes to the LLM service.
pub const PROMPT_STEP_CALLER: &str = "workflows.pipeline.prompt_step";

/// Why an LLM call failed. `Debug` prints only the variant, never the error text.
#[derive(Clone, PartialEq, Eq)]
pub enum PromptFailure {
    /// Python's `OSError`, `RuntimeError` or `ValueError`: the step output carries it.
    Handled(String),
    /// Any other exception: it propagates with its own text and fails the run unprefixed.
    Other(String),
}

impl std::fmt::Debug for PromptFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let variant = match self {
            Self::Handled(_) => "Handled",
            Self::Other(_) => "Other",
        };
        formatter
            .debug_tuple(variant)
            .field(&format_args!("<redacted>"))
            .finish()
    }
}

/// The LLM service's `call_feature(feature_config, prompt, caller=...)`.
pub trait PromptRunner: Send + Sync {
    fn call_feature<'a>(
        &'a self,
        feature_config: &'a Value,
        prompt: &'a str,
        caller: &'a str,
    ) -> BoxFuture<'a, Result<String, PromptFailure>>;
}

/// Run one rendered prompt: `{"response": text}` on success,
/// `{"response": "", "error": text}` for a handled failure, and
/// `{"error": "prompt step requires llm_service but none configured"}` without a runner.
/// Any other failure is returned as [`ExecError::Host`] with its own text.
pub async fn run_prompt_step(
    runner: Option<&dyn PromptRunner>,
    prompt: &str,
    feature_config: &Value,
) -> Result<Value, ExecError> {
    let Some(runner) = runner else {
        return Ok(json!({"error": "prompt step requires llm_service but none configured"}));
    };
    match runner
        .call_feature(feature_config, prompt, PROMPT_STEP_CALLER)
        .await
    {
        Ok(response) => Ok(json!({"response": response})),
        Err(PromptFailure::Handled(error)) => Ok(json!({"response": "", "error": error})),
        Err(PromptFailure::Other(error)) => Err(ExecError::Host(error)),
    }
}
