//! Pipeline output rendering.
//!
//! Mirrors `src/gobby/workflows/pipeline_executor_outputs.py`.

use gobby_runtime::pystr;
use serde_json::{Map, Value};

use super::coerce::numeric;
use super::expression::pure_expression;
use super::{RenderFailure, StepRenderer};

/// Coerce a rendered output string back to a native value: after stripping and lower-casing,
/// `true`, `false` and `none` become booleans and null, then Python `int()` and `float()`
/// parses are tried. Non-strings pass through.
///
/// Mirrors `_coerce_rendered_value` (`pipeline_executor_outputs.py:9-32`).
pub fn coerce_rendered_value(value: Value) -> Value {
    let Value::String(text) = &value else {
        return value;
    };
    match pystr::lower(pystr::strip(text)).as_str() {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "none" => Value::Null,
        _ => numeric(text).unwrap_or(value),
    }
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
    let render_context = if renderer.has_templates() {
        renderer.build_render_context(context)
    } else {
        Map::new()
    };
    let mut outputs = Map::new();
    let Some(declared) = pipeline.get("outputs").and_then(Value::as_object) else {
        return Ok(outputs);
    };
    for (name, expression) in declared {
        let value = match expression {
            Value::String(text) if text.contains("${{") => match pure_expression(text) {
                Some(source) => match renderer.resolve_expression(source, &render_context)? {
                    resolved @ Value::String(_) => coerce_rendered_value(resolved),
                    resolved => resolved,
                },
                None => coerce_rendered_value(Value::String(
                    renderer.render_string(text, &render_context)?,
                )),
            },
            Value::String(text) if text.starts_with('$') => {
                renderer.resolve_reference(text, context)
            }
            other => other.clone(),
        };
        outputs.insert(name.clone(), value);
    }
    Ok(outputs)
}
