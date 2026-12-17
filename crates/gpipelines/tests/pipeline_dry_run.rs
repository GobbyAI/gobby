use std::fs;
use std::path::Path;

use gobby_pipelines::dry_run::{StepOutcome, trace_pipeline};
use gobby_pipelines::render::Context;
use gobby_templates::decode_definition_yaml;
use gobby_templates::sync::pipelines::is_bundled_pipeline_path;
use serde_json::json;

const TODAY: &str = "2026-01-10";

#[test]
fn trace_renders_steps_and_passes_inert_typed_results_forward() {
    let definition = json!({
        "name": "trace-transfer",
        "type": "pipeline",
        "inputs": {"message": {"type": "string"}},
        "steps": [
            {"id": "prepare", "exec": "echo {{ inputs.message }}"},
            {"id": "consume", "condition": "steps.prepare.success", "mcp": {
                "server": "synthetic",
                "tool": "receive",
                "arguments": {"count": "${{ steps.prepare.output.count }}"},
            }},
        ],
    });
    let inputs = json!({"message": "sample"});
    let results = json!({"prepare": {"success": true, "output": {"count": 7}}});
    let trace = trace_pipeline(
        definition,
        inputs.as_object().unwrap(),
        results.as_object().unwrap(),
        TODAY,
    )
    .unwrap();

    assert_eq!(trace.len(), 2);
    assert_eq!(trace[0].id, "prepare");
    let StepOutcome::Rendered(prepare) = &trace[0].outcome else {
        panic!("expected the first step to render");
    };
    assert_eq!(prepare["exec"], "echo sample");
    assert_eq!(trace[1].id, "consume");
    let StepOutcome::Rendered(consume) = &trace[1].outcome else {
        panic!("expected the second step to render");
    };
    assert_eq!(consume["mcp"]["arguments"]["count"], 7);
}

#[test]
fn trace_skips_steps_without_accessing_the_host_or_rendering_their_fields() {
    let definition = json!({
        "name": "trace-host",
        "type": "pipeline",
        "steps": [
            {
                "id": "probe",
                "condition": "project_file_exists('Cargo.toml')",
                "exec": "echo {{ inputs.unavailable.value }}",
            },
            {"id": "after", "exec": "echo {{ today }}"},
        ],
    });
    let trace = trace_pipeline(definition, &Context::new(), &Context::new(), TODAY).unwrap();

    assert_eq!(trace.len(), 2);
    assert!(matches!(trace[0].outcome, StepOutcome::Skipped));
    let StepOutcome::Rendered(after) = &trace[1].outcome else {
        panic!("expected rendering to continue after a skipped step");
    };
    assert_eq!(after["exec"], "echo 2026-01-10");
}

#[test]
fn trace_distinguishes_failed_conditions_and_failed_rendering() {
    let definition = json!({
        "name": "trace-failures",
        "type": "pipeline",
        "steps": [
            {"id": "bad-condition", "condition": "(", "exec": "echo unused"},
            {"id": "bad-render", "exec": "echo {{ "},
            {"id": "after", "exec": "echo next"},
        ],
    });
    let trace = trace_pipeline(definition, &Context::new(), &Context::new(), TODAY).unwrap();

    assert_eq!(trace.len(), 3);
    assert!(matches!(trace[0].outcome, StepOutcome::ConditionFailed(_)));
    assert!(matches!(trace[1].outcome, StepOutcome::RenderFailed(_)));
    assert!(matches!(trace[2].outcome, StepOutcome::Rendered(_)));
}

#[test]
fn traces_every_syntactically_valid_bundled_pipeline_through_the_inert_engine() {
    let shared = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src/gobby/install/shared");
    let mut count = 0;
    for directory in ["workflows", "workflows/pipelines"] {
        for entry in fs::read_dir(shared.join(directory)).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(&shared).unwrap();
            if !path.is_file() || !is_bundled_pipeline_path(relative) {
                continue;
            }
            let content = fs::read_to_string(&path).unwrap();
            let definition = decode_definition_yaml(&content)
                .unwrap_or_else(|error| panic!("invalid YAML in {}: {error}", relative.display()));
            if definition["type"] != "pipeline" {
                continue;
            }
            let steps = definition["steps"].as_array().map_or(0, Vec::len);
            let trace = trace_pipeline(definition, &Context::new(), &Context::new(), TODAY)
                .unwrap_or_else(|error| {
                    panic!("invalid pipeline in {}: {error}", relative.display())
                });
            assert_eq!(
                trace.len(),
                steps,
                "trace length for {}",
                relative.display()
            );
            count += 1;
        }
    }
    assert!(count > 0, "enumeration must reach the bundled pipelines");
}
