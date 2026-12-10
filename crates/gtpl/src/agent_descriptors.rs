//! Inert descriptor data; no handler or registry registration.

use serde_json::{Value, json};

/// Serialized discovery shapes and observed success-field metadata, detached
/// from any executable tool or caller context.
pub fn agent_descriptor_data() -> Vec<Value> {
    vec![
        descriptor(
            "list_agent_definitions",
            "List agent definitions",
            json!({"enabled":{"type":"boolean"},"project_id":{"type":"string"},"surface_filter":{"type":"string"}}),
            &[],
            &["agents", "count"],
        ),
        descriptor(
            "get_agent_definition",
            "Get agent definition details",
            json!({"name":{"type":"string"}}),
            &["name"],
            &["agent"],
        ),
        descriptor(
            "create_agent_definition",
            "Agent definition creation",
            json!({"name":{"type":"string"},"definition":{"type":"object"},"project_path":{"type":"string"},"make_template":{"type":"boolean","default":false}}),
            &["name", "definition"],
            &["agent"],
        ),
        descriptor(
            "toggle_agent_definition",
            "Agent definition status",
            json!({"name":{"type":"string"},"enabled":{"type":"boolean"}}),
            &["name", "enabled"],
            &["agent"],
        ),
        descriptor(
            "delete_agent_definition",
            "Agent definition deletion",
            json!({"name":{"type":"string"},"force":{"type":"boolean","default":false}}),
            &["name"],
            &["deleted"],
        ),
        descriptor(
            "update_agent_rules",
            "Agent rule data",
            json!({"name":{"type":"string"},"add":{"type":"array"},"remove":{"type":"array"},"project_path":{"type":"string"},"make_template":{"type":"boolean","default":false}}),
            &["name"],
            &["rules"],
        ),
        descriptor(
            "update_agent_variables",
            "Agent variable data",
            json!({"name":{"type":"string"},"set_vars":{"type":"object"},"remove":{"type":"array"},"project_path":{"type":"string"},"make_template":{"type":"boolean","default":false}}),
            &["name"],
            &["variables"],
        ),
        descriptor(
            "update_agent_step_workflow",
            "Agent step-workflow data",
            json!({"name":{"type":"string"},"step_workflow":{"type":"object"},"clear_step_workflow":{"type":"boolean","default":false},"project_path":{"type":"string"},"make_template":{"type":"boolean","default":false}}),
            &["name"],
            &["step_workflow", "step_count"],
        ),
    ]
}

fn descriptor(
    name: &str,
    label: &str,
    properties: Value,
    required: &[&str],
    result_fields: &[&str],
) -> Value {
    json!({
        "brief": {"name": name, "brief": label},
        "full": {"name": name, "description": label, "inputSchema": {
            "type": "object", "properties": properties, "required": required,
        }},
        "result_fields": result_fields,
    })
}
