//! One tool per enabled pipeline that is marked `expose_as_tool`.

use std::sync::Arc;

use gobby_core::mcp::ToolDefinition;
use serde_json::{Map, Value, json};

use super::{ExecutionToolPorts, fail, run, verified};
use crate::resolve::DiscoveredPipeline;

const PREFIX: &str = "pipeline:";

/// How much of a stored name a log line shows, in characters before escaping.
const LOGGED_NAME: usize = 32;

/// A pipeline whose name no tool can have is left out and logged. Every other one is listed, and
/// the pipeline left out can still be run by its name.
pub(super) fn tools(
    ports: &Arc<ExecutionToolPorts>,
    discovered: &[DiscoveredPipeline],
) -> Vec<ToolDefinition> {
    discovered
        .iter()
        .filter(|pipeline| {
            pipeline.definition["enabled"] == true && pipeline.definition["expose_as_tool"] == true
        })
        .filter_map(|pipeline| {
            let tool = tool(ports, pipeline);
            if tool.is_none() {
                let start: String = pipeline.name.chars().take(LOGGED_NAME).collect();
                tracing::warn!(
                    pipeline_id = %pipeline.id,
                    "Pipeline '{}' is not listed as a tool: a tool name has no control character \
                     and at most 128 characters",
                    start.escape_debug()
                );
            }
            tool
        })
        .collect()
}

fn tool(ports: &Arc<ExecutionToolPorts>, pipeline: &DiscoveredPipeline) -> Option<ToolDefinition> {
    let name = pipeline.name.clone();
    let description = match pipeline.definition["description"].as_str() {
        Some(text) if !text.is_empty() => text.to_owned(),
        _ => format!("Run the {name} pipeline"),
    };
    let ports = Arc::clone(ports);
    ToolDefinition::exposed(
        format!("{PREFIX}{name}"),
        description,
        input_schema(&pipeline.definition["inputs"]),
        move |context, args| {
            let ports = Arc::clone(&ports);
            let name = name.clone();
            async move {
                let mut inputs = match args {
                    Value::Object(inputs) => inputs,
                    _ => Map::new(),
                };
                // The session is the caller's, never an argument.
                inputs.remove("session_id");
                let continuation = inputs
                    .remove("continuation_prompt")
                    .and_then(|prompt| prompt.as_str().map(str::to_owned));
                Ok(match verified(&context) {
                    Ok(caller) => run(&ports, &context, caller, &name, inputs, continuation).await,
                    Err(error) => Err(error),
                }
                .unwrap_or_else(|error| fail(&error)))
            }
        },
    )
    .ok()
}

/// Python's `_build_input_schema`. An input without a default is required, and an input written
/// as a bare value is text with that default.
fn input_schema(inputs: &Value) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for (name, input) in inputs.as_object().into_iter().flatten() {
        let Some(input) = input.as_object() else {
            properties.insert(name.clone(), json!({"type": "string", "default": input}));
            continue;
        };
        let mut property = Map::new();
        let kind = input.get("type").cloned();
        property.insert("type".to_owned(), kind.unwrap_or_else(|| json!("string")));
        for field in ["description", "default"] {
            if let Some(value) = input.get(field) {
                property.insert(field.to_owned(), value.clone());
            }
        }
        if !input.contains_key("default") {
            required.push(name.clone());
        }
        properties.insert(name.clone(), Value::Object(property));
    }
    properties.insert(
        "continuation_prompt".to_owned(),
        json!({
            "type": "string",
            "description": "Instructions for what to do when the pipeline completes. \
                            Included in the completion notification sent to subscribers.",
        }),
    );
    // Python's stored definitions reach it with sorted keys, so it lists these by name.
    required.sort();
    let mut schema = json!({"type": "object", "properties": properties});
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}
