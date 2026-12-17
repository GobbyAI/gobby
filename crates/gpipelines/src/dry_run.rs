//! Dormant pipeline rendering and condition trace.

use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_workflows::templates::Templates;
use serde_json::Value;

use crate::model;
use crate::render::{ConditionFailure, Context, StepRenderError, StepRenderer};

/// An inert observation for one pipeline step.
#[derive(Debug)]
pub struct StepTrace {
    pub id: String,
    pub outcome: StepOutcome,
}

/// The result of checking and rendering a step during a dry run.
#[derive(Debug)]
pub enum StepOutcome {
    Rendered(Value),
    Skipped,
    ConditionFailed(ConditionFailure),
    RenderFailed(StepRenderError),
}

/// Trace a definition with supplied inputs, step results and date.
///
/// Results become visible to later steps after their own step renders successfully.
/// The trace uses an empty environment and has no project path or action executor.
pub fn trace_pipeline(
    definition: Value,
    inputs: &Context,
    step_results: &Context,
    today: &str,
) -> Result<Vec<StepTrace>, DomainError> {
    let mut definition = model::normalize(definition)?;
    let Value::Array(steps) = definition["steps"].take() else {
        return Err(model::invalid("Pipeline steps must be a list"));
    };
    let renderer = StepRenderer::new(Some(Arc::new(Templates::new())))
        .with_env(Vec::new())
        .with_today(today)
        .with_strict_conditions(true);
    let mut context = Context::from_iter([
        ("inputs".to_owned(), Value::Object(inputs.clone())),
        ("steps".to_owned(), Value::Object(Context::new())),
    ]);
    let mut trace = Vec::with_capacity(steps.len());
    for step in steps {
        let Some(id) = step["id"].as_str() else {
            return Err(model::invalid("Pipeline step id must be a string"));
        };
        let outcome = match renderer.should_run_step(&step, &context) {
            Ok(true) => match renderer.render_step(&step, &context) {
                Ok(rendered) => {
                    if let Some(result) = step_results.get(id) {
                        context["steps"][id] = result.clone();
                    }
                    StepOutcome::Rendered(rendered)
                }
                Err(error) => StepOutcome::RenderFailed(error),
            },
            Ok(false) => StepOutcome::Skipped,
            Err(error) => StepOutcome::ConditionFailed(error),
        };
        trace.push(StepTrace {
            id: id.to_owned(),
            outcome,
        });
    }
    Ok(trace)
}
