use std::path::Path;

use anyhow::Result;
use gobby_plans::expansion::{ContractCompileInput, compile_contract_spec, validate_compiled_spec};
use serde_json::json;

const PLAN: &str = r#"> **Plan ID:** task-1-synthetic

## P1 Phase
`kind: framing`

### 1.1 Work [category: docs]
`kind: deliverable`

Target: `docs/synthetic.md`

Body.

**Acceptance:**
- 1.1.1 — Docs exist. file: `docs/synthetic.md`

## M1 Task Manifest
`kind: manifest`

```yaml
- title: Work
  category: docs
  task_type: feature
  validation_criteria: "1.1.1: Docs exist. file: `docs/synthetic.md`"
  labels: ["covers:task-1-synthetic:1.1:1.1.1"]
  source_section: "1.1"
  tdd: false
```
"#;

#[test]
fn contract_manifest_compiles_one_leaf_with_the_recorded_spec_shape() -> Result<()> {
    let path = Path::new(".gobby/plans/task-1-synthetic.md");
    let compiled = compile_contract_spec(
        ContractCompileInput {
            markdown: PLAN,
            plan_path: path,
            parent_task_id: "synthetic-parent",
            parent_title: "Fallback title",
            parent_description: "Fallback description",
            tdd_skills: &[],
        },
        |_| None,
    )
    .map_err(anyhow::Error::msg)?;
    assert_eq!(
        compiled,
        json!({
            "contract_plan": true,
            "deferrals": [],
            "deliverable_count": 1,
            "dependencies": [],
            "execution_groups": [],
            "parent_task_id": "synthetic-parent",
            "phases": [{
                "id": "phase-p1",
                "summary": "Phase",
                "task_ids": ["1.1::single"],
                "test_intent": {
                    "behaviors": [],
                    "entry_criteria": [concat!(
                        "TDD-required leaves provide red, green, refactor/final-green, ",
                        "exact command, test-quality evidence, and test-types audit ",
                        "(mypy ratchet) evidence for Python test changes."
                    )],
                    "suggested_test_files": [],
                    "summary": "Validate Phase 1 leaves with focused evidence."
                },
                "title": "P1: Phase"
            }],
            "plan_file": path,
            "plan_id": "task-1-synthetic",
            "tasks": [{
                "additional_skills": [],
                "affected_files": ["docs/synthetic.md"],
                "assigned_agent": null,
                "category": "docs",
                "description": concat!(
                    "Plan section `1.1`.\n\nTarget: `docs/synthetic.md`\n\nBody.\n\n",
                    "Acceptance items:\n- 1.1.1: Docs exist. file: `docs/synthetic.md`\n\n",
                    "## Agent Selection\nUnassigned: no unique enabled spawn definition matches ",
                    "the category and domain. Choose an assigned_agent explicitly or update ",
                    "definition routing declarations."
                ),
                "external_blocked_by": [],
                "id": "1.1::single",
                "implementation_domain": null,
                "labels": ["covers:task-1-synthetic:1.1:1.1.1"],
                "phase_id": "phase-p1",
                "priority": 2,
                "source_section_id": "1.1",
                "task_id": "1.1::single",
                "task_type": "feature",
                "tdd_required": false,
                "title": "Work",
                "validation": concat!(
                    "1.1.1: Docs exist. file: `docs/synthetic.md`\n",
                    "Acceptance artifacts:\n- 1.1.1: file: `docs/synthetic.md`"
                )
            }],
            "tdd_mode": "skill_backed",
            "version": 1
        })
    );
    assert_eq!(validate_compiled_spec(&compiled)["valid"], true);
    Ok(())
}

#[test]
fn tdd_manifest_leaf_uses_the_supplied_skills_and_registry_assignment() -> Result<()> {
    let markdown = PLAN
        .replace("category: docs", "category: code")
        .replace("tdd: false", "implementation_domain: backend\n  tdd: true");
    let skills = vec![
        "synthetic-red-check".to_owned(),
        "synthetic-green-check".to_owned(),
    ];
    let spec = compile_contract_spec(
        ContractCompileInput {
            markdown: &markdown,
            plan_path: Path::new(".gobby/plans/task-1-synthetic.md"),
            parent_task_id: "synthetic-parent",
            parent_title: "Fallback title",
            parent_description: "Fallback description",
            tdd_skills: &skills,
        },
        |entry| {
            assert_eq!(entry.category, "code");
            assert_eq!(entry.implementation_domain.as_deref(), Some("backend"));
            Some("synthetic-assignee".to_owned())
        },
    )
    .map_err(anyhow::Error::msg)?;
    let leaf = &spec["tasks"][0];
    assert_eq!(leaf["assigned_agent"], "synthetic-assignee");
    assert_eq!(leaf["tdd_required"], true);
    assert_eq!(leaf["additional_skills"], json!(skills));
    assert_eq!(
        leaf["labels"],
        json!(["covers:task-1-synthetic:1.1:1.1.1", "tdd:required"])
    );
    assert!(
        leaf["validation"]
            .as_str()
            .is_some_and(|value| value.contains("TDD evidence required:"))
    );
    Ok(())
}
