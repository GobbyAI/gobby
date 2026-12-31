use std::path::Path;

use anyhow::{Context, Result};
use gobby_plans::expansion::{
    ContractManifest, derive_manifest_entries, prepare_contract_manifest,
};
use gobby_plans::validation::validate_implementation_structure;
use serde_json::json;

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
fn reviewed_routing_changes_only_routing_fields() -> Result<()> {
    let path = Path::new(".gobby/plans/task-1-synthetic.md");
    let structure = validate_implementation_structure(path, PLAN.as_bytes(), None)
        .map_err(|errors| anyhow::anyhow!("{errors:?}"))?;
    let routing = json!({"1.1": {
        "category": "code", "task_type": "bug", "implementation_domain": "backend",
        "depends_on": [], "tdd": false
    }});
    let entries = derive_manifest_entries(&structure, routing.as_object().context("routing")?)
        .map_err(anyhow::Error::msg)?;
    assert_eq!(
        entries,
        [json!({
            "title": "Work", "category": "code", "task_type": "bug",
            "implementation_domain": "backend", "depends_on": [], "tdd": false,
            "validation_criteria": "1.1.1: Docs exist. file: `docs/synthetic.md`",
            "labels": ["covers:task-1-synthetic:1.1:1.1.1"], "source_section": "1.1"
        })]
    );
    Ok(())
}

#[test]
fn reviewed_routing_refuses_unknown_sections_and_plan_owned_fields() -> Result<()> {
    let path = Path::new(".gobby/plans/task-1-synthetic.md");
    let structure = validate_implementation_structure(path, PLAN.as_bytes(), None)
        .map_err(|errors| anyhow::anyhow!("{errors:?}"))?;
    for (routing, expected) in [
        (json!({"9.9": {}}), "unknown deliverables: 9.9"),
        (
            json!({"1.1": {"title": "Replace"}}),
            "unsupported fields: title",
        ),
        (
            json!({"1.1": {"depends_on": ["1.1"]}}),
            "cannot depend on itself",
        ),
        (
            json!({"1.1": {"category": "code", "assigned_agent": "synthetic-agent"}}),
            "assigned_agent is forbidden for category code",
        ),
        (
            json!({"1.1": {"implementation_domain": "backend"}}),
            "implementation_domain is forbidden for category docs",
        ),
    ] {
        let result = derive_manifest_entries(&structure, routing.as_object().context("routing")?);
        let error = result.expect_err("invalid reviewed routing must be refused");
        assert!(error.contains(expected), "{error}");
    }
    Ok(())
}

#[test]
fn reviewed_routing_expands_phase_dependencies_and_sets_non_code_agent() -> Result<()> {
    let path = Path::new(".gobby/plans/task-1-synthetic.md");
    let plan = format!(
        "{PLAN}\n## P2 Follow-up\n`kind: framing`\n\n\
         ### 2.1 Follow-up docs [category: docs]\n`kind: deliverable`\n\n\
         Target: `docs/follow-up.md`\n\n**Acceptance:**\n\
         - 2.1.1 — Follow-up exists. file: `docs/follow-up.md`\n"
    );
    let structure = validate_implementation_structure(path, plan.as_bytes(), None)
        .map_err(|errors| anyhow::anyhow!("{errors:?}"))?;
    let routing = json!({"2.1": {
        "assigned_agent": "synthetic-agent", "depends_on": ["P1", "1.1"]
    }});
    let entries = derive_manifest_entries(&structure, routing.as_object().context("routing")?)
        .map_err(anyhow::Error::msg)?;
    assert_eq!(entries[1]["depends_on"], json!(["1.1"]));
    assert_eq!(entries[1]["assigned_agent"], "synthetic-agent");
    assert!(entries[1].get("implementation_domain").is_none());
    Ok(())
}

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
            .is_err_and(|error| error.message.contains("must use path::test_symbol"))
    );
}

#[test]
fn a_manifest_marker_with_no_entries_refuses_instead_of_falling_back() {
    let plan = format!("{PLAN}\n## M1 Task Manifest\n`kind: manifest`\n\n```yaml\n[]\n```\n");
    assert!(
        prepare_contract_manifest(Path::new("task-1-synthetic.md"), plan.as_bytes(), None)
            .is_err_and(|error| error
                .message
                .contains("manifest YAML must be a non-empty list"))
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
