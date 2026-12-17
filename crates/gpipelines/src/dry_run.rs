//! Dormant pipeline rendering and condition trace.

use gobby_core::domain_error::DomainError;
use serde_json::Value;

use crate::render::{ConditionFailure, Context, StepRenderError};

/// An inert observation for one pipeline step.
#[derive(Debug)]
pub struct StepTrace {
    pub id: String,
    pub outcome: StepOutcome,
}

#[derive(Debug)]
pub enum StepOutcome {
    Rendered(Value),
    Skipped,
    ConditionFailed(ConditionFailure),
    RenderFailed(StepRenderError),
}

/// Trace a definition with supplied inputs, step results and date.
pub fn trace_pipeline(
    _definition: Value,
    _inputs: &Context,
    _step_results: &Context,
    _today: &str,
) -> Result<Vec<StepTrace>, DomainError> {
    Ok(Vec::new())
}
