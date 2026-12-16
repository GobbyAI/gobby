#[path = "../src/spawn_resume_metadata.rs"]
pub mod spawn_resume_metadata;

use serde_json::{Map, Value, json};
use spawn_resume_metadata::{ResumeLaunchFacts, build_resume_metadata};

fn launch_facts<'a>(
    sandbox_config: &'a Map<String, Value>,
    initial_variables: &'a Map<String, Value>,
) -> ResumeLaunchFacts<'a> {
    ResumeLaunchFacts {
        provider: "codex",
        model: Some("model-example"),
        requested_reasoning_effort: Some("high"),
        effective_reasoning_effort: Some("medium"),
        reasoning_required: true,
        reasoning_status: "clamped",
        reasoning_message: Some("Selected the available reasoning level"),
        sandbox_config,
        cwd: "/project/workspace",
        project_id: "project-example",
        project_path: "/project/main",
        parent_session_id: "parent-example",
        checkout_mode: "worktree",
        worktree_id: Some("worktree-example"),
        clone_id: None,
        branch_name: Some("feature/example"),
        base_branch: "main",
        base_commit_sha: None,
        task_id: Some("task-example"),
        task_ref: Some("#42"),
        stage_name: None,
        agent_slug: Some("snapshot-seat"),
        workflow: Some("sample-workflow"),
        initial_variables,
        prewarm_pre_commit_store: true,
        placement: None,
    }
}

#[test]
fn snapshot_matches_version_one_initial_payload() {
    let sandbox_config = Map::from_iter([("enabled".into(), json!(true))]);
    let initial_variables = Map::from_iter([("work".into(), json!({"steps": [1, null]}))]);
    let placement = Map::from_iter([("workspace_id".into(), json!("workspace-example"))]);
    let facts = ResumeLaunchFacts {
        placement: Some(&placement),
        ..launch_facts(&sandbox_config, &initial_variables)
    };

    assert_eq!(
        build_resume_metadata(&facts),
        json!({
            "version": 1,
            "provider": "codex",
            "model": "model-example",
            "requested_reasoning_effort": "high",
            "effective_reasoning_effort": "medium",
            "reasoning_required": true,
            "reasoning_status": "clamped",
            "reasoning_message": "Selected the available reasoning level",
            "sandbox_config": {"enabled": true},
            "approval_mode": "auto",
            "auto_approve": true,
            "cwd": "/project/workspace",
            "workspace_path": "/project/workspace",
            "project_id": "project-example",
            "project_path": "/project/main",
            "parent_session_id": "parent-example",
            "checkout_mode": "worktree",
            "worktree_id": "worktree-example",
            "clone_id": null,
            "branch_name": "feature/example",
            "base_branch": "main",
            "base_commit_sha": null,
            "task_id": "task-example",
            "task_ref": "#42",
            "stage_name": null,
            "agent_slug": "snapshot-seat",
            "workflow": "sample-workflow",
            "initial_variables": {"work": {"steps": [1, null]}},
            "prewarm_pre_commit_store": true,
            "provider_native_session_id": null,
            "env": {},
            "sandbox_args": [],
            "sandbox_env": {},
            "config_overrides": [],
            "placement": {"workspace_id": "workspace-example"}
        })
    );
}

#[test]
fn omits_missing_placement_and_preserves_an_empty_placement() {
    let empty = Map::new();
    let mut facts = launch_facts(&empty, &empty);
    assert_eq!(build_resume_metadata(&facts).get("placement"), None);

    facts.placement = Some(&empty);
    assert_eq!(
        build_resume_metadata(&facts).get("placement"),
        Some(&json!({}))
    );
}

#[test]
fn initial_variables_do_not_populate_launch_enrichment() {
    let sandbox_config = Map::new();
    let initial_variables = Map::from_iter([
        ("env".into(), json!({"EXAMPLE": "user variable"})),
        ("sandbox_args".into(), json!(["example"])),
        ("sandbox_env".into(), json!({"EXAMPLE": "sandbox variable"})),
        ("config_overrides".into(), json!(["example=true"])),
        (
            "provider_native_session_id".into(),
            json!("variable-session"),
        ),
    ]);
    let facts = launch_facts(&sandbox_config, &initial_variables);
    let snapshot = build_resume_metadata(&facts);

    assert_eq!(snapshot.get("env"), Some(&json!({})));
    assert_eq!(snapshot.get("sandbox_args"), Some(&json!([])));
    assert_eq!(snapshot.get("sandbox_env"), Some(&json!({})));
    assert_eq!(snapshot.get("config_overrides"), Some(&json!([])));
    assert_eq!(
        snapshot.get("provider_native_session_id"),
        Some(&Value::Null)
    );
    assert_eq!(
        snapshot["initial_variables"],
        Value::Object(initial_variables)
    );
}
