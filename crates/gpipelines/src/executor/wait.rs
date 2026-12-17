//! The `wait` step handler and its completion seam.
//!
//! Mirrors `_execute_wait_step` (`src/gobby/workflows/pipeline_executor_steps.py:126-176`).

use std::time::Duration;

use serde_json::Value;
use uuid::Uuid;

use super::context::truthy;
use super::host::{BoxFuture, ExecError};
use super::steps::step_id;

/// One wait for a completion.
///
/// `project_id`, `execution_id` and `session_id` come from the persisted run. They are
/// context only: they say who waits, not what may be waited on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitRequest {
    pub completion_id: Uuid,
    /// How long to wait; `None` waits without a deadline.
    pub timeout: Option<Duration>,
    /// The project of the run's execution row.
    pub project_id: Uuid,
    pub execution_id: Uuid,
    /// The session the run executes under: its child session, or the caller's.
    pub session_id: Option<Uuid>,
}

/// Why a wait ended without a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitFailure {
    /// The completion is unknown (Python's `KeyError`). It never means "not allowed".
    NotRegistered,
    /// The timeout passed first (Python's `TimeoutError`).
    TimedOut,
}

/// The completion registry's `wait(completion_id, timeout=...)`
/// (`src/gobby/events/completion_registry.py:225-254`).
///
/// The host owns the deadline; the executor never sleeps. Dropping the returned future ends
/// the wait.
///
/// As in Python, no scope restriction is applied: a step may wait on any known completion,
/// whatever its project or session. The ids in [`WaitRequest`] are context only, and an
/// implementation must not answer [`WaitFailure::NotRegistered`] because of them.
///
/// An implementation must never log the result, which can carry another run's output.
pub trait WaitHost: Send + Sync {
    /// The completion's result, unchanged.
    fn wait(&self, request: WaitRequest) -> BoxFuture<'_, Result<Value, WaitFailure>>;
}

/// Run one rendered wait step.
///
/// Without a host a missing `completion_id` is refused first, then the missing registry.
/// Python appends the rendered wait object to the first text; here it stays fixed, so no
/// rendered value is stored.
pub(super) async fn run_wait_step(
    host: Option<&dyn WaitHost>,
    rendered: &Value,
) -> Result<Value, ExecError> {
    // RED stub: a configured host is never asked.
    if host.is_some() {
        return Err(ExecError::Host("wait step placeholder".to_owned()));
    }
    let wait = rendered.get("wait").unwrap_or(&Value::Null);
    if !wait.get("completion_id").is_some_and(truthy) {
        return Err(ExecError::Invalid(
            "wait step requires completion_id".to_owned(),
        ));
    }
    Err(ExecError::Runtime(format!(
        "wait step '{}' requires a completion_registry but none is configured on the \
         PipelineExecutor",
        step_id(rendered)
    )))
}
