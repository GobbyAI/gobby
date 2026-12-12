use gobby_templates::agent_descriptors::agent_descriptor_data;
use serde_json::{Value, json};

#[test]
fn inert_agent_descriptor_data_matches_names_schemas_and_projection_shapes() {
    let descriptors = agent_descriptor_data();
    let expected = [
        (
            "list_agent_definitions",
            json!({"enabled":{"type":"boolean"},"project_id":{"type":"string"},"surface_filter":{"type":"string"}}),
            json!([]),
            json!(["agents", "count"]),
        ),
        (
            "get_agent_definition",
            json!({"name":{"type":"string"}}),
            json!(["name"]),
            json!(["agent"]),
        ),
        (
            "create_agent_definition",
            json!({"name":{"type":"string"},"definition":{"type":"object"},"project_path":{"type":"string"},"make_template":{"type":"boolean","default":false}}),
            json!(["name", "definition"]),
            json!(["agent"]),
        ),
        (
            "toggle_agent_definition",
            json!({"name":{"type":"string"},"enabled":{"type":"boolean"}}),
            json!(["name", "enabled"]),
            json!(["agent"]),
        ),
        (
            "delete_agent_definition",
            json!({"name":{"type":"string"},"force":{"type":"boolean","default":false}}),
            json!(["name"]),
            json!(["deleted"]),
        ),
        (
            "update_agent_rules",
            json!({"name":{"type":"string"},"add":{"type":"array"},"remove":{"type":"array"},"project_path":{"type":"string"},"make_template":{"type":"boolean","default":false}}),
            json!(["name"]),
            json!(["rules"]),
        ),
        (
            "update_agent_variables",
            json!({"name":{"type":"string"},"set_vars":{"type":"object"},"remove":{"type":"array"},"project_path":{"type":"string"},"make_template":{"type":"boolean","default":false}}),
            json!(["name"]),
            json!(["variables"]),
        ),
        (
            "update_agent_step_workflow",
            json!({"name":{"type":"string"},"step_workflow":{"type":"object"},"clear_step_workflow":{"type":"boolean","default":false},"project_path":{"type":"string"},"make_template":{"type":"boolean","default":false}}),
            json!(["name"]),
            json!(["step_workflow", "step_count"]),
        ),
    ];
    assert_eq!(descriptors.len(), expected.len());
    for (descriptor, (name, properties, required, result_fields)) in
        descriptors.iter().zip(expected)
    {
        let brief = &descriptor["brief"];
        let full = &descriptor["full"];
        assert_eq!(brief.as_object().unwrap().len(), 2);
        assert_eq!(brief["name"], name);
        assert!(brief["brief"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(full.as_object().unwrap().len(), 3);
        assert_eq!(full["name"], name);
        assert!(full["description"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(
            full["inputSchema"],
            json!({"type":"object","properties": properties,"required": required})
        );
        assert!(
            full["inputSchema"]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .eq(properties.as_object().unwrap().keys())
        );
        assert_eq!(descriptor["result_fields"], result_fields);
    }
    let encoded = serde_json::to_string(&descriptors).unwrap();
    let decoded: Vec<Value> = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, descriptors);
}
