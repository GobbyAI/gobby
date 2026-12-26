//! Compiled spec validation preserves the existing expansion result shape.

use gobby_plans::expansion::validate_compiled_spec;
use serde_json::json;

#[test]
fn compiled_expansion_keeps_counts_and_plan_path() {
    let spec = json!({
        "plan_file": ".gobby/plans/compiler-fixture.md",
        "phases": [{"id": "phase-1", "task_ids": ["a"]}],
        "tasks": [{
            "id": "a", "title": "Compile plan", "phase_id": "phase-1",
            "description": "Targets:\n- `src/expansion/compile.rs::compile`",
            "affected_files": ["src/expansion/"],
            "category": "code", "task_type": "task", "implementation_domain": "backend"
        }],
        "dependencies": []
    });

    assert_eq!(
        validate_compiled_spec(&spec),
        json!({
            "valid": true, "errors": [], "task_count": 1, "phase_count": 1,
            "plan_file": ".gobby/plans/compiler-fixture.md"
        })
    );
}

#[test]
fn compiled_expansion_reports_missing_target_and_bad_blocker() {
    let spec = json!({
        "phases": [{"id": "phase-1", "task_ids": ["a"]}],
        "tasks": [{
            "id": "a", "title": "Compile plan", "phase_id": "phase-1",
            "description": "Targets:\n- `src/expansion/compile.rs::compile`",
            "affected_files": ["src/elsewhere.rs"]
        }],
        "dependencies": [{"task_id": "a", "depends_on": "missing"}]
    });

    assert_eq!(
        validate_compiled_spec(&spec),
        json!({
            "valid": false,
            "errors": [
                "Task a Targets missing from affected_files: src/expansion/compile.rs. Add these paths to affected_files before applying.",
                "Dependency a -> missing references unknown blocker"
            ],
            "task_count": 1, "phase_count": 1, "plan_file": null
        })
    );
}

#[test]
fn compiled_expansion_reports_a_dependency_cycle_once() {
    let spec = json!({
        "phases": [{"id": "phase-1", "task_ids": ["a", "b"]}],
        "tasks": [
            {"id": "a", "title": "Compile plan", "phase_id": "phase-1"},
            {"id": "b", "title": "Validate output", "phase_id": "phase-1"}
        ],
        "dependencies": [
            {"task_id": "a", "depends_on": "b"},
            {"task_id": "b", "depends_on": "a"}
        ]
    });

    assert_eq!(
        validate_compiled_spec(&spec),
        json!({
            "valid": false,
            "errors": ["Compiled spec dependency graph contains a cycle"],
            "task_count": 2, "phase_count": 1, "plan_file": null
        })
    );
}
