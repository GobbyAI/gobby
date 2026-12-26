use std::path::Path;

use anyhow::Result;
use gobby_plans::expansion::{ContractCompileInput, compile_contract_spec};
use serde_json::json;

#[test]
fn contract_preserves_phase_roots_internal_edges_and_deferred_sections() -> Result<()> {
    let compiled = compile_contract_spec(
        ContractCompileInput {
            markdown: r##"> **Plan ID:** synthetic-dependencies

## P1 Start
`kind: framing`

### 1.1 Prepare
`kind: deliverable`

**Acceptance:**
- 1.1.1 — Prepared. file: `docs/prepare.md`

## P2 Finish (#21)
`kind: framing`

### 2.1 Report (depends: #21, #22)
`kind: deliverable`

**Acceptance:**
- 2.1.1 — Reported. file: `docs/report.md`

## D1 Follow-up (depends: P2, #23)
`kind: deferred`

```yaml
deferral:
  task_ref: "#24"
  reason: Tracked separately
  owner: synthetic-owner
  original_acceptance_items: [D1.1]
```

## M1 Task Manifest
`kind: manifest`

```yaml
- title: Prepare
  category: docs
  task_type: task
  validation_criteria: Verify preparation
  tdd: false
  labels: ["covers:synthetic-dependencies:1.1:1.1.1"]
  source_section: "1.1"
- title: Report
  category: docs
  task_type: task
  validation_criteria: Verify reporting
  tdd: false
  depends_on: ["1.1"]
  labels: ["covers:synthetic-dependencies:2.1:2.1.1"]
  source_section: "2.1"
```
"##,
            plan_path: Path::new("synthetic-dependencies.md"),
            parent_task_id: "synthetic-parent",
            parent_title: "Fallback",
            parent_description: "",
            tdd_skills: &[],
        },
        |_| None,
    )
    .map_err(anyhow::Error::msg)?;
    assert_eq!(compiled["phases"][0]["task_ids"], json!(["1.1::single"]));
    assert_eq!(compiled["phases"][1]["title"], "P2: Finish");
    assert_eq!(compiled["phases"][1]["root_task_ref"], "#21");
    assert_eq!(compiled["phases"][1]["task_ids"], json!(["2.1::single"]));
    assert_eq!(compiled["tasks"][1]["external_blocked_by"], json!(["#22"]));
    assert_eq!(
        compiled["dependencies"],
        json!([{"task_id": "2.1::single", "depends_on": "1.1::single"}])
    );
    assert_eq!(
        compiled["deferrals"],
        json!([{
            "section_id": "D1",
            "title": "Follow-up",
            "task_ref": "#24",
            "depends_on": ["2.1"],
            "reason": "Tracked separately",
            "owner": "synthetic-owner",
            "original_acceptance_items": [{
                "item_id": "D1.1",
                "prose": "D1.1",
                "artifact_kind": "behavior",
                "artifact_ref": "D1.1"
            }],
            "external_blocked_by": ["#23"]
        }])
    );
    Ok(())
}
