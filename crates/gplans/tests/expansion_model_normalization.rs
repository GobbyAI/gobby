use anyhow::{Context, Result};
use gobby_plans::expansion::normalize_model_spec;
use serde_json::{Value, json};

#[test]
fn model_normalization_matches_the_recorded_compiled_only_spec() -> Result<()> {
    let catalog: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/catalog/catalog_plans/expansion.json"
    ))?;
    let case = catalog["cases"]
        .as_array()
        .context("catalog cases")?
        .iter()
        .find(|case| case["id"] == "start_model_output_compiled_only")
        .context("compiled-only oracle")?;
    let expected = &case["expect"]["result"]["outcome"]["run"]["compiled_spec"];
    let actual = normalize_model_spec(
        &case["kwargs"]["model"]["output"],
        expected["parent_task_id"].as_str().context("parent task")?,
        "Fallback title",
        "Fallback description",
        None,
        |_| None,
    )
    .map_err(anyhow::Error::msg)?;
    assert_eq!(&actual, expected);
    Ok(())
}

#[test]
fn model_normalization_rejects_an_empty_task_list() {
    let result = normalize_model_spec(
        &json!({"tasks": []}),
        "synthetic-parent",
        "Fallback title",
        "",
        None,
        |_| None,
    );
    assert_eq!(result, Err("Compiled spec returned no tasks".to_owned()));
}

#[test]
fn model_assignments_use_the_selector_and_normalize_task_aliases() -> Result<()> {
    let raw = json!({
        "plan_file": "from-model.md",
        "tasks": [
            {"id": "first", "assigned_agent": "unregistered-worker", "priority": "3",
             "parallel_group": "check", "validation_criteria": "The file exists"},
            {"id": "second", "phase_id": "testing", "assigned_agent": "unregistered-worker",
             "execution_group": "check", "depends_on": ["first"]}
        ],
        "dependencies": [{"task_id": "second", "depends_on": "first"}]
    });
    let result = normalize_model_spec(
        &raw,
        "synthetic-parent",
        "Fallback title",
        "Fallback description",
        Some("from-run.md"),
        |task| (task["id"] == "second").then(|| "registered-worker".to_owned()),
    )
    .map_err(anyhow::Error::msg)?;
    assert!(result["tasks"][0]["assigned_agent"].is_null());
    assert_eq!(result["tasks"][1]["assigned_agent"], "registered-worker");
    assert_eq!(result["tasks"][0]["priority"], 3);
    assert_eq!(result["tasks"][0]["validation"], "The file exists");
    assert_eq!(result["plan_file"], "from-run.md");
    assert_eq!(result["phases"][0]["task_ids"], json!(["first"]));
    assert_eq!(result["phases"][1]["task_ids"], json!(["second"]));
    assert_eq!(result["dependencies"], raw["dependencies"]);
    assert_eq!(
        result["execution_groups"],
        json!([{"id": "check", "mode": "parallel", "task_ids": ["first", "second"]}])
    );
    Ok(())
}
