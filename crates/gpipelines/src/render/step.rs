//! The step fields `render_step` renders (`renderer.py:179-220`).

use gobby_runtime::pystr;
use serde_json::{Value, json};

use super::{ArgumentOptions, Context, StepRenderCause, StepRenderer, coerce_value};

/// Render each templated field of `step` in place, in Python's order.
pub(super) fn render_fields(
    renderer: &StepRenderer,
    step: &mut Value,
    context: &Context,
) -> Result<(), StepRenderCause> {
    let render = |text: &str| {
        renderer
            .render_string(text, context)
            .map_err(StepRenderCause::Render)
    };
    let arguments = |fields: &Context, options: ArgumentOptions| {
        renderer
            .render_mcp_arguments(fields, context, options)
            .map_err(StepRenderCause::Render)
    };
    let dropping = ArgumentOptions {
        coerce_strings: true,
        drop_none: true,
    };

    if let Some(Value::String(exec)) = step.get("exec")
        && !exec.is_empty()
    {
        step["exec"] = Value::String(render(exec)?);
    }
    if let Some(Value::String(timeout)) = step.get("timeout_seconds") {
        let rendered = coerce_value(Value::String(render(timeout)?));
        step["timeout_seconds"] = validated_timeout(rendered).map_err(StepRenderCause::Timeout)?;
    }
    if let Some(Value::String(prompt)) = step.get("prompt")
        && !prompt.is_empty()
    {
        step["prompt"] = Value::String(render(prompt)?);
    }
    if let Some(Value::Object(fields)) = step.pointer("/mcp/arguments")
        && !fields.is_empty()
    {
        step["mcp"]["arguments"] = Value::Object(arguments(fields, dropping)?);
    }
    if let Some(Value::Object(invoke)) = step.get("invoke_pipeline")
        && !invoke.is_empty()
    {
        let mut invoke = invoke.clone();
        if let Some(Value::String(name)) = invoke.get("name") {
            let name = render(name)?;
            invoke.insert("name".to_owned(), Value::String(name));
        }
        if let Some(Value::Object(fields)) = invoke.get("arguments") {
            let options = ArgumentOptions {
                coerce_strings: false,
                drop_none: true,
            };
            let rendered = arguments(fields, options)?;
            invoke.insert("arguments".to_owned(), Value::Object(rendered));
        }
        step["invoke_pipeline"] = Value::Object(invoke);
    }
    if let Some(Value::Object(wait)) = step.get("wait")
        && !wait.is_empty()
    {
        step["wait"] = Value::Object(arguments(wait, dropping)?);
    }
    Ok(())
}

/// Revalidate a rendered, coerced timeout as `PipelineStep.validate_timeout_seconds` does
/// (`pipeline_models.py:68-84`): null stays null, a positive finite number becomes a float,
/// and a string must still be a whole `${{ expr }}` template.
fn validated_timeout(value: Value) -> Result<Value, String> {
    match &value {
        Value::Null => Ok(value),
        Value::Bool(_) => Err("timeout_seconds must be a positive number".to_owned()),
        Value::Number(number) => match number.as_f64() {
            Some(seconds) if seconds.is_finite() && seconds > 0.0 => Ok(json!(seconds)),
            _ => Err("timeout_seconds must be greater than 0".to_owned()),
        },
        Value::String(text)
            if pystr::strip(text)
                .strip_prefix("${{")
                .and_then(|inner| inner.strip_suffix("}}"))
                .is_some_and(|inner| !pystr::strip(inner).is_empty()) =>
        {
            Ok(value)
        }
        _ => Err("timeout_seconds must be a positive number or template expression".to_owned()),
    }
}
