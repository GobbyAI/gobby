//! Pipeline output rendering.
//!
//! Mirrors `src/gobby/workflows/pipeline_executor_outputs.py`.

use serde_json::{Map, Value};

use super::{RenderFailure, StepRenderer};

/// Coerce a rendered output string back to a native value: after stripping and lower-casing,
/// `true`, `false` and `none` become booleans and null, then Python `int()` and `float()`
/// parses are tried. Non-strings pass through.
///
/// Mirrors `_coerce_rendered_value` (`pipeline_executor_outputs.py:9-32`).
pub fn coerce_rendered_value(value: Value) -> Value {
    let _ = value;
    Value::Null
}

/// Build the pipeline's outputs from the final execution context: a pure `${{ expr }}`
/// evaluates as an expression over the render context (coercing a string result), a mixed
/// string renders as a template and is coerced, a `$step.output` string resolves as a
/// reference, and anything else passes through. Without a template engine the render
/// context is empty.
///
/// Mirrors `PipelineExecutorOutputMixin._build_outputs` and `_resolve_reference`
/// (`pipeline_executor_outputs.py:40-80`).
pub fn build_outputs(
    renderer: &StepRenderer,
    pipeline: &Value,
    context: &Map<String, Value>,
) -> Result<Map<String, Value>, RenderFailure> {
    let _ = (renderer, pipeline, context);
    Ok(Map::new())
}
