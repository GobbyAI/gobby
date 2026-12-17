//! The `wait` step handler and its completion seam.
//!
//! Mirrors `_execute_wait_step` (`src/gobby/workflows/pipeline_executor_steps.py:126-176`).

use std::time::Duration;

use serde_json::Value;
use uuid::Uuid;

use super::Run;
use super::context::truthy;
use super::host::{BoxFuture, ExecError};
use super::steps::step_id;
use crate::render::parse_float;

/// The wait without a usable `timeout`, in seconds.
const DEFAULT_TIMEOUT: f64 = 600.0;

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

/// Run one rendered wait step of `run` and return the completion's result unchanged.
///
/// A missing `completion_id` is refused first, then a missing host. Python appends the
/// rendered wait object to the first text and names any unknown id; here the first text is
/// fixed and only a canonical UUID is named, so no other rendered value is stored.
pub(super) async fn run_wait_step(
    host: Option<&dyn WaitHost>,
    rendered: &Value,
    run: &Run<'_>,
) -> Result<Value, ExecError> {
    let wait = rendered.get("wait").unwrap_or(&Value::Null);
    let Some(id) = wait.get("completion_id").filter(|id| truthy(id)) else {
        return Err(ExecError::Invalid(
            "wait step requires completion_id".to_owned(),
        ));
    };
    let Some(host) = host else {
        return Err(ExecError::Runtime(format!(
            "wait step '{}' requires a completion_registry but none is configured on the \
             PipelineExecutor",
            step_id(rendered)
        )));
    };
    let timeout = wait_limit(wait.get("timeout"));
    let Some(completion_id) = canonical_uuid(id) else {
        return Err(ExecError::Host(
            "Completion event not registered".to_owned(),
        ));
    };
    let request = WaitRequest {
        completion_id,
        timeout,
        project_id: run.execution.project_id,
        execution_id: run.execution.id,
        session_id: run.sessions.pipeline,
    };
    host.wait(request).await.map_err(|failure| {
        ExecError::Host(match failure {
            // `str(KeyError(text))` is the quoted text.
            WaitFailure::NotRegistered => {
                format!("\"Completion event '{completion_id}' not registered\"")
            }
            // `str(TimeoutError())` is empty.
            WaitFailure::TimedOut => String::new(),
        })
    })
}

/// Python `float(timeout)` as a wait limit: 600 seconds when it is absent, refused by
/// `float()` or NaN, zero when it has already passed, and `None` (no deadline) when it is
/// infinite or past what a [`Duration`] holds.
fn wait_limit(timeout: Option<&Value>) -> Option<Duration> {
    let seconds = match timeout {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::Bool(flag)) => Some(f64::from(u8::from(*flag))),
        Some(Value::String(text)) => parse_float(text),
        _ => None,
    }
    .filter(|seconds| !seconds.is_nan())
    .unwrap_or(DEFAULT_TIMEOUT);
    // `max` keeps a negative value out of the conversion, so its only failure is overflow.
    Duration::try_from_secs_f64(seconds.max(0.0)).ok()
}

/// The id in `value` when it is the canonical lowercase hyphenated text of a UUID. Python
/// matches ids exactly, and `Uuid::parse_str` alone also reads other spellings.
fn canonical_uuid(value: &Value) -> Option<Uuid> {
    let text = value.as_str()?;
    Uuid::parse_str(text)
        .ok()
        .filter(|id| id.to_string() == text)
}
