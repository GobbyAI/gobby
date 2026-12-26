use std::path::Path;

use anyhow::{Context, Result};
use gobby_plans::expansion::{ContractManifest, prepare_contract_manifest};

const PLAN: &str = r#"> **Plan ID:** task-1-synthetic

## P1 Phase
`kind: framing`

### 1.1 Work [category: docs]
`kind: deliverable`

Target: `docs/synthetic.md`

**Acceptance:**
- 1.1.1 — Docs exist. file: `docs/synthetic.md`
"#;

#[test]
fn missing_manifest_is_built_in_memory_and_the_result_is_stable() -> Result<()> {
    let plan_path = Path::new(".gobby/plans/task-1-synthetic.md");
    let ContractManifest::Synthesized(bytes) =
        prepare_contract_manifest(plan_path, PLAN.as_bytes(), None).map_err(anyhow::Error::msg)?
    else {
        anyhow::bail!("expected an in-memory manifest candidate");
    };
    let candidate = String::from_utf8(bytes)?;
    assert!(candidate.starts_with(PLAN));
    let manifest = candidate
        .split_once("```yaml\n")
        .and_then(|(_, block)| block.split_once("\n```"))
        .map(|(yaml, _)| yaml)
        .context("M1 YAML")?;
    let manifest: serde_json::Value = serde_yaml::from_str(manifest)?;
    assert_eq!(
        manifest,
        serde_json::json!([{
            "title": "Work",
            "category": "docs",
            "task_type": "feature",
            "depends_on": [],
            "validation_criteria": "1.1.1: Docs exist. file: `docs/synthetic.md`",
            "labels": ["covers:task-1-synthetic:1.1:1.1.1"],
            "tdd": false,
            "source_section": "1.1"
        }])
    );
    assert!(matches!(
        prepare_contract_manifest(plan_path, candidate.as_bytes(), None),
        Ok(ContractManifest::Existing)
    ));
    assert_eq!(
        prepare_contract_manifest(plan_path, PLAN.as_bytes(), None).map_err(anyhow::Error::msg)?,
        ContractManifest::Synthesized(candidate.into_bytes())
    );
    Ok(())
}

#[test]
fn malformed_test_reference_refuses_manifest_preparation() {
    let plan = PLAN.replace(
        "file: `docs/synthetic.md`",
        "test: `tests/test_synthetic.py`",
    );
    assert!(
        prepare_contract_manifest(Path::new("task-1-synthetic.md"), plan.as_bytes(), None)
            .is_err_and(|error| error.contains("must use path::test_symbol"))
    );
}

#[test]
fn a_manifest_marker_with_no_entries_refuses_instead_of_falling_back() {
    let plan = format!("{PLAN}\n## M1 Task Manifest\n`kind: manifest`\n\n```yaml\n[]\n```\n");
    assert!(
        prepare_contract_manifest(Path::new("task-1-synthetic.md"), plan.as_bytes(), None)
            .is_err_and(|error| error.contains("manifest YAML must be a non-empty list"))
    );
}

#[test]
fn legacy_markdown_remains_eligible_for_model_compilation() {
    assert!(matches!(
        prepare_contract_manifest(
            Path::new("legacy.md"),
            b"# Legacy plan\n\nImplement the documented behavior.\n",
            None
        ),
        Ok(ContractManifest::Legacy)
    ));
}
