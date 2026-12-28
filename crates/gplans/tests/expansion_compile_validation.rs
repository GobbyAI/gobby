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

#[test]
fn compiled_expansion_refuses_duplicate_tasks_unknown_phases_and_self_dependencies() {
    let spec = json!({
        "phases": [{"id": "phase-1", "task_ids": ["a"]}],
        "tasks": [
            {"id": "a", "title": "Compile plan"},
            {"id": "a", "title": "Verify results", "phase_id": "missing"}
        ],
        "dependencies": [{"task_id": "a", "depends_on": "a"}]
    });

    assert_eq!(
        validate_compiled_spec(&spec),
        json!({
            "valid": false,
            "errors": [
                "Task IDs must be unique",
                "Task a references unknown phase None",
                "Task a references unknown phase missing",
                "Task a cannot depend on itself"
            ],
            "task_count": 2, "phase_count": 1, "plan_file": null
        })
    );
}

#[test]
fn compiled_expansion_reports_missing_and_mistyped_fields() {
    let spec = json!({
        "tasks": [{"id": "a", "task_type": 2, "implementation_domain": false}]
    });

    assert_eq!(
        validate_compiled_spec(&spec),
        json!({
            "valid": false,
            "errors": [
                "Compiled spec contains no phases",
                "Task a references unknown phase None",
                "Task a is missing a title",
                "Task a has unsupported task_type:2",
                "Task a has unsupported implementation_domain:False"
            ],
            "task_count": 1, "phase_count": 0, "plan_file": null
        })
    );
}

#[test]
fn compiled_expansion_reports_non_text_scope_entries_without_losing_target_coverage() {
    let spec = json!({
        "phases": [{"id": "phase-1", "task_ids": ["a"]}],
        "tasks": [{
            "id": "a", "title": "Validate output", "phase_id": "phase-1",
            "description": "Targets:\n- `src/expansion/compile.rs::compile`",
            "affected_files": ["src/expansion/compile.rs", 42]
        }]
    });

    assert_eq!(
        validate_compiled_spec(&spec),
        json!({
            "valid": false,
            "errors": ["Task a affected_files entries must be strings"],
            "task_count": 1, "phase_count": 1, "plan_file": null
        })
    );
}

#[test]
fn compiled_expansion_preserves_legacy_covered_absolute_and_parent_targets() {
    for target in ["/tmp/outside.rs", "../outside.rs", "src/../outside.rs"] {
        let result = validate_path_scope(target, json!([target]));
        assert_eq!(result["valid"], true, "{target}: {result}");
        assert_eq!(result["errors"], json!([]), "{target}: {result}");
    }
}

#[test]
fn compiled_expansion_preserves_legacy_extra_absolute_and_parent_scope_entries() {
    let result = validate_path_scope(
        "src/inside.rs",
        json!([
            "src/inside.rs",
            "../outside.rs",
            "src/../outside.rs",
            "/tmp/outside.rs"
        ]),
    );
    assert_eq!(result["valid"], true, "{result}");
    assert_eq!(result["errors"], json!([]), "{result}");
}

fn validate_path_scope(target: &str, affected_files: serde_json::Value) -> serde_json::Value {
    validate_compiled_spec(&json!({
        "phases": [{"id": "phase-1", "task_ids": ["a"]}],
        "tasks": [{
            "id": "a", "title": "Validate output", "phase_id": "phase-1",
            "description": format!("Targets:\n- `{target}`"),
            "affected_files": affected_files
        }]
    }))
}
