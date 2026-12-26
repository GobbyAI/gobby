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
