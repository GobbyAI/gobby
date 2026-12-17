use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainErrorClass;
use gobby_pipelines::model::{normalize, parse_yaml};
use gobby_pipelines::resolve::{discover, resolve};
use gobby_pipelines::store::{DefinitionSource, PipelineDefinitionRow};
use serde_json::{Value, json};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(1);
const OTHER_PROJECT: Uuid = Uuid::from_u128(2);

fn row(name: &str, project_id: Option<Uuid>, definition_json: Value) -> PipelineDefinitionRow {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    PipelineDefinitionRow {
        id: Uuid::from_u128(u128::from(NEXT_ID.fetch_add(1, Ordering::Relaxed))),
        project_id,
        name: name.into(),
        description: None,
        enabled: true,
        enabled_pinned: false,
        version: "3.1".into(),
        definition_json,
        canvas_json: None,
        source: if project_id.is_some() {
            DefinitionSource::Project
        } else {
            DefinitionSource::Installed
        },
        tags: None,
        created_at: DateTime::<Utc>::UNIX_EPOCH,
        updated_at: DateTime::<Utc>::UNIX_EPOCH,
        deleted_at: None,
    }
}

fn definition(name: &str) -> Value {
    json!({"name": name, "steps": [{"id": "describe", "prompt": "Describe the input"}]})
}

#[test]
fn yaml_and_json_normalize_to_the_same_model() {
    let yaml = parse_yaml(
        r#"
defaults: &defaults
  name: describe
  version: 2
<<: *defaults
enabled: "yes"
extra_metadata: discarded
steps:
  - id: describe
    prompt: Describe the input
    timeout_seconds: 2
    extra_metadata: discarded
"#,
    );
    assert!(yaml.is_ok(), "YAML should decode and normalize");
    let model = yaml.unwrap();
    let from_json = normalize(json!({
        "name": "describe", "version": 2, "enabled": "yes",
        "steps": [{"id": "describe", "prompt": "Describe the input", "timeout_seconds": 2}]
    }))
    .unwrap();
    assert_eq!(model, from_json);
    assert_eq!(model["version"], "2");
    assert_eq!(model["priority"], 100);
    assert_eq!(model["enabled"], true);
    assert_eq!(model["outputs"], json!({}));
    assert_eq!(model["steps"][0]["tools"], json!([]));
    assert_eq!(model["steps"][0]["timeout_seconds"], json!(2.0));
    assert!(model.get("extra_metadata").is_none());
    assert!(model["steps"][0].get("extra_metadata").is_none());
}

#[test]
fn model_rejects_invalid_shapes_and_allows_deprecated_empty_steps() {
    let mut empty = json!({"name": "retired", "deprecated": true});
    let result = normalize(empty.clone());
    assert!(result.is_ok(), "a deprecated pipeline can have no steps");
    assert_eq!(result.unwrap()["steps"], json!([]));
    empty["deprecated"] = json!(false);
    for input in [
        empty,
        json!({"name": "invalid", "type": "other", "deprecated": true}),
        json!({"name": "invalid", "deprecated": true, "tags": ["\u{00a0}"]}),
        json!({"name": "invalid", "steps": [{"id": "run", "prompt": "text", "wait": {}}]}),
        json!({"name": "invalid", "steps": [{"id": "run", "prompt": "text", "activate_workflow": null}]}),
        json!({"name": "invalid", "steps": [{"id": "run", "prompt": "text", "timeout_seconds": true}]}),
        json!({"name": "invalid", "steps": [{"id": "run", "mcp": {"tool": "inspect"}}]}),
        json!({"name": "invalid", "steps": [{"id": "same", "wait": {}}, {"id": "same", "wait": {}}]}),
    ] {
        assert_eq!(
            normalize(input).unwrap_err().class(),
            DomainErrorClass::Validation
        );
    }
}

#[test]
fn loader_checks_unknown_and_forward_references_and_accepts_earlier_steps() {
    let mut body = json!({
        "name": "inspect",
        "steps": [
            {"id": "first", "prompt": "Describe $inputs.item"},
            {"id": "last", "prompt": "Use $first.output.item", "condition": "$first.approved"}
        ],
        "outputs": {"summary": "$last.output"}
    });
    let valid = resolve(&[row("inspect", None, body.clone())], "inspect", None);
    assert!(
        valid.is_ok(),
        "earlier step and output references should resolve"
    );
    body["steps"][0]["input"] = json!("$last.output");
    let forward = resolve(&[row("inspect", None, body.clone())], "inspect", None).unwrap_err();
    assert!(forward.message().contains("appears later"));
    body["steps"][0]["input"] = json!("$missing.output");
    let unknown = resolve(&[row("inspect", None, body)], "inspect", None).unwrap_err();
    assert!(unknown.message().contains("unknown step 'missing'"));
}

#[test]
fn loader_rejects_failure_check_after_matching_completed_check() {
    let body = json!({
        "name": "inspect", "steps": [
            {"id": "describe", "prompt": "Describe the input"},
            {"id": "finish", "prompt": "Finish", "condition": "steps.describe.output.status == 'completed'"},
            {"id": "stop", "mcp": {"server": "internal", "tool": "fail_pipeline"},
             "condition": "steps.describe.output.status != \"completed\""}
        ]
    });
    let error = resolve(&[row("inspect", None, body)], "inspect", None).unwrap_err();
    assert!(
        error
            .message()
            .contains("Place fail_pipeline before the completed path")
    );
}

#[test]
fn project_selection_requires_an_explicit_override_of_bundled_rows() {
    let mut global = row("inspect", None, definition("inspect"));
    global.tags = Some(vec!["gobby".into()]);
    let mut local = row("inspect", Some(PROJECT), definition("different"));
    local.enabled = false;
    let mut rows = [global, local];
    let refused = resolve(&rows, "inspect", Some(PROJECT)).unwrap_err();
    assert!(
        refused
            .message()
            .contains("conflicts with a bundled Gobby template"),
        "the conflicting project row should require an override"
    );
    rows[1].tags = Some(vec!["OVERRIDE:TRUE".into()]);
    let resolved = resolve(&rows, "inspect", Some(PROJECT)).unwrap().unwrap();
    assert_eq!(resolved["name"], "inspect");
    assert_eq!(resolved["enabled"], false);
    assert_eq!(resolved["tags"], json!(["OVERRIDE:TRUE"]));
    let fallback = resolve(&rows, "inspect", Some(OTHER_PROJECT))
        .unwrap()
        .unwrap();
    assert_eq!(fallback["enabled"], true);
}

#[test]
fn inheritance_deep_merges_maps_and_preserves_parent_step_positions() {
    let parent = row(
        "base",
        None,
        json!({
            "name": "base", "inputs": {"task": {"kind": "text", "description": "parent"}},
            "steps": [
                {"id": "first", "prompt": "First"},
                {"id": "second", "prompt": "Second"}
            ]
        }),
    );
    let child = row(
        "local",
        Some(PROJECT),
        json!({
            "name": "untrusted", "extends": "base", "inputs": {"task": {"description": "child"}},
            "steps": [
                {"id": "second", "prompt": "Updated $first.output"},
                {"id": "third", "prompt": "Third $second.output"}
            ]
        }),
    );
    let result = resolve(&[parent, child], "local", Some(PROJECT));
    assert!(
        result.is_ok(),
        "a project pipeline may extend a global pipeline"
    );
    let model = result.unwrap().unwrap();
    assert_eq!(model["name"], "local");
    assert_eq!(model["version"], "3.1");
    assert_eq!(
        model["inputs"],
        json!({"task": {"kind": "text", "description": "child"}})
    );
    let steps = model["steps"].as_array().unwrap();
    let ids: Vec<_> = steps
        .iter()
        .map(|step| step["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["first", "second", "third"]);
    assert_eq!(steps[1]["prompt"], "Updated $first.output");
}

#[test]
fn missing_parents_are_optional_but_inheritance_cycles_are_refused() {
    let mut input = definition("child");
    input["extends"] = json!("missing");
    let result = resolve(&[row("child", None, input.clone())], "child", None);
    assert!(result.is_ok(), "a valid child can load without its parent");
    input["extends"] = json!("child");
    let error = resolve(&[row("child", None, input)], "child", None).unwrap_err();
    assert!(error.message().contains("Circular 'extends'"));
}

#[test]
fn discovery_is_enabled_only_project_first_and_does_not_resolve_parents() {
    let mut imported = definition("imported");
    imported["priority"] = json!(900);
    let mut global = row("base", None, definition("base"));
    global.tags = Some(vec!["gobby".into()]);
    let mut hidden = row("hidden", Some(PROJECT), definition("hidden"));
    hidden.enabled = false;
    let mut tombstone = row("gone", Some(PROJECT), definition("gone"));
    tombstone.deleted_at = Some(DateTime::<Utc>::UNIX_EPOCH);
    let rows = [
        global,
        row("base", Some(PROJECT), definition("base")),
        row("imported", Some(PROJECT), imported),
        row("foreign", Some(OTHER_PROJECT), definition("foreign")),
        row(
            "invalid",
            Some(PROJECT),
            json!({"name": "invalid", "extends": "base"}),
        ),
        row("visible", None, definition("visible")),
        hidden,
        tombstone,
    ];
    let listed = discover(&rows, Some(PROJECT));
    let names: Vec<_> = listed.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["base", "imported", "visible"]);
    assert!(listed[0].is_project);
    assert_eq!(listed[0].id, rows[1].id);
    assert!(!listed[2].is_project);
}
