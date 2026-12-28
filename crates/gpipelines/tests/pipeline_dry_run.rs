use std::fs;
use std::path::Path;
use std::process::Command;

use gobby_pipelines::dry_run::{StepOutcome, trace_pipeline};
use gobby_pipelines::render::Context;
use gobby_templates::decode_definition_yaml;
use gobby_templates::sync::pipelines::is_bundled_pipeline_path;
use serde_json::{Value, json};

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
fn inert_trace_matches_the_python_step_renderer() {
    let fixture = json!({
        "definition": {
            "name": "trace-parity",
            "type": "pipeline",
            "inputs": {"message": {"type": "string"}},
            "steps": [
                {"id": "prepare", "exec": "echo {{ inputs.message }}"},
                {"id": "consume", "condition": "steps.prepare.success", "mcp": {
                    "server": "synthetic", "tool": "receive",
                    "arguments": {"count": "${{ steps.prepare.output.count }}"},
                }},
                {"id": "skip", "condition": "not steps.prepare.success", "exec": "echo {{ "},
                {"id": "bad-condition", "condition": "(", "exec": "echo unused"},
                {"id": "bad-render", "exec": "echo {{ "},
                {"id": "after", "exec": "echo next"},
            ],
        },
        "inputs": {"message": "sample"},
        "results": {"prepare": {"success": true, "output": {"count": 7}}},
    });
    let trace = trace_pipeline(
        fixture["definition"].clone(),
        fixture["inputs"].as_object().unwrap(),
        fixture["results"].as_object().unwrap(),
        TODAY,
    )
    .unwrap();
    let native: Vec<Value> = trace
        .iter()
        .map(|step| match &step.outcome {
            StepOutcome::Rendered(rendered) => {
                if let Some(command) = rendered["exec"].as_str() {
                    json!([step.id, "exec", command])
                } else {
                    json!([
                        step.id,
                        "mcp",
                        rendered["mcp"]["server"],
                        rendered["mcp"]["tool"],
                        rendered["mcp"]["arguments"]
                    ])
                }
            }
            StepOutcome::Skipped => json!([step.id, "skipped"]),
            StepOutcome::ConditionFailed(_) => json!([step.id, "condition-error"]),
            StepOutcome::RenderFailed(_) => json!([step.id, "render-error"]),
        })
        .collect();

    if let Some(mut python) = python_traces(&[fixture]) {
        assert_eq!(json!(native), python.remove(0));
    }
}

fn python_traces(fixtures: &[Value]) -> Option<Vec<Value>> {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if std::env::var_os("GOBBY_TEST_PROTECT").is_none() && !checkout.join(".venv").is_dir() {
        eprintln!("skipped Python oracle: run uv sync --frozen in this checkout");
        return None;
    }
    let oracle = Command::new("uv")
        .current_dir(checkout)
        .env_remove("DATABASE_URL")
        .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
        .args([
            "run",
            "--no-sync",
            "python",
            "-c",
            r#"
import json
import sys
from gobby.workflows.pipeline.renderer import StepRenderer
from gobby.workflows.pipeline_models import PipelineDefinition
from gobby.workflows.templates import TemplateEngine

from gobby.workflows.pipeline import renderer as renderer_module

renderer_module.host_local_today = lambda: sys.argv[1]
renderer = StepRenderer(TemplateEngine(), allowed_env_keys=frozenset(), strict_conditions=True)

def trace(fixture):
    context = {"inputs": fixture["inputs"], "steps": {}}
    rows = []
    for step in PipelineDefinition.model_validate(fixture["definition"]).steps:
        try:
            run = renderer.should_run_step(step, context)
        except ValueError:
            rows.append([step.id, "condition-error"])
            continue
        if not run:
            rows.append([step.id, "skipped"])
            continue
        try:
            rendered = renderer.render_step(step, context)
        except ValueError:
            rows.append([step.id, "render-error"])
            continue
        if step.id in fixture["results"]:
            context["steps"][step.id] = fixture["results"][step.id]
        if rendered.exec is not None:
            action = ["exec", rendered.exec]
        elif rendered.mcp is not None:
            action = ["mcp", rendered.mcp.server, rendered.mcp.tool, rendered.mcp.arguments]
        else:
            action = ["rendered"]
        rows.append([step.id, *action])
    return rows

print(json.dumps([trace(json.loads(fixture)) for fixture in sys.argv[2:]]))
"#,
        ])
        .arg(TODAY)
        .args(fixtures.iter().map(Value::to_string))
        .output()
        .expect("invoke the Python dry-run oracle");
    assert!(
        oracle.status.success(),
        "{}",
        String::from_utf8_lossy(&oracle.stderr)
    );
    Some(serde_json::from_slice(&oracle.stdout).expect("Python dry-run traces"))
}

#[test]
fn traces_every_syntactically_valid_bundled_pipeline_through_the_inert_engine() {
    let shared = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src/gobby/install/shared");
    let mut fixtures = Vec::new();
    let mut native_ids = Vec::new();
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
            let trace = trace_pipeline(definition.clone(), &Context::new(), &Context::new(), TODAY)
                .unwrap_or_else(|error| {
                    panic!("invalid pipeline in {}: {error}", relative.display())
                });
            assert_eq!(
                trace.len(),
                steps,
                "trace length for {}",
                relative.display()
            );
            native_ids.push(trace.into_iter().map(|step| step.id).collect::<Vec<_>>());
            fixtures.push(json!({"definition": definition, "inputs": {}, "results": {}}));
        }
    }
    assert!(
        !fixtures.is_empty(),
        "enumeration must reach the bundled pipelines"
    );
    let Some(python) = python_traces(&fixtures) else {
        return;
    };
    let python_ids: Vec<Vec<String>> = python
        .iter()
        .map(|trace| {
            trace
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row[0].as_str().unwrap().to_owned())
                .collect()
        })
        .collect();
    assert_eq!(native_ids, python_ids);
}
