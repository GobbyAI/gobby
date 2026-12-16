#[path = "../src/spawn_initial_variables.rs"]
pub mod spawn_initial_variables;

use serde_json::{Map, json};
use spawn_initial_variables::{
    SpawnLocalContext, SpawnVariableFacts, SpawnVariableReasoning, build_initial_variables,
};

#[test]
fn projects_supplied_launch_facts_over_defaults() {
    let defaults = Map::from_iter([
        ("execution_mode".into(), json!("one_shot")),
        ("_local_context_route".into(), json!("old")),
        ("_local_context_observation".into(), json!("old")),
        ("assigned_task_id".into(), json!("old-task")),
        ("prompt".into(), json!("old prompt")),
        ("branch_name".into(), json!("old-branch")),
        ("factory_default".into(), json!(true)),
    ]);
    let route = json!({"source": "local"});
    let facts = SpawnVariableFacts {
        local_context: Some(SpawnLocalContext {
            route: &route,
            observation: None,
        }),
        reasoning: Some(SpawnVariableReasoning {
            requested_effort: Some("high"),
            effective_effort: Some("medium"),
            required: true,
            status: "clamped",
        }),
        execution_mode: "interactive",
        task_id: Some("task-example"),
        task_seq_num: Some(42),
        parent_session_id: "parent-example",
        enhanced_prompt: "launch prompt",
        clone_id: Some("clone-example"),
        worktree_id: Some("worktree-example"),
        reused_worktree: true,
        branch_name: Some("feature/example"),
        base_commit_sha: Some("commit-example"),
        ..SpawnVariableFacts::default()
    };

    assert_eq!(
        json!(build_initial_variables(&defaults, &facts)),
        json!({
            "execution_mode": "interactive",
            "_local_context_route": {"source": "local"},
            "_local_context_observation": null,
            "_requested_reasoning_effort": "high",
            "_effective_reasoning_effort": "medium",
            "_reasoning_required": true,
            "_reasoning_status": "clamped",
            "assigned_task_id": "#42",
            "assigned_task_uuid": "task-example",
            "parent_session_id": "parent-example",
            "prompt": "launch prompt",
            "additional_skills": [],
            "clone_id": "clone-example",
            "worktree_id": "worktree-example",
            "reused_worktree": true,
            "branch_name": "feature/example",
            "base_commit_sha": "commit-example",
            "factory_default": true
        })
    );
}

#[test]
fn drops_stale_context_and_preserves_unowned_defaults() {
    let defaults = Map::from_iter([
        ("_local_context_route".into(), json!({"source": "old"})),
        ("_local_context_observation".into(), json!("old")),
        ("_reasoning_status".into(), json!("factory")),
        ("assigned_task_id".into(), json!(null)),
        ("prompt".into(), json!("factory prompt")),
        ("base_commit_sha".into(), json!("factory-base")),
    ]);
    let facts = SpawnVariableFacts {
        execution_mode: "one_shot",
        parent_session_id: "parent-example",
        base_commit_sha: Some(""),
        ..SpawnVariableFacts::default()
    };
    let variables = build_initial_variables(&defaults, &facts);

    assert_eq!(variables.get("_local_context_route"), None);
    assert_eq!(variables.get("_local_context_observation"), None);
    assert_eq!(variables["_reasoning_status"], json!("factory"));
    assert_eq!(variables["parent_session_id"], json!("parent-example"));
    assert_eq!(variables["prompt"], json!("factory prompt"));
    assert_eq!(variables["base_commit_sha"], json!("factory-base"));
}

#[test]
fn normalizes_skills_and_honors_task_override() {
    let defaults = Map::from_iter([(
        "additional_skills".into(),
        json!(["factory", 17, "factory", null]),
    )]);
    let mut facts = SpawnVariableFacts {
        execution_mode: "one_shot",
        task_id: Some("task-example"),
        task_seq_num: Some(0),
        ..SpawnVariableFacts::default()
    };
    let variables = build_initial_variables(&defaults, &facts);
    assert_eq!(
        variables["additional_skills"],
        json!(["factory", "factory"])
    );
    assert_eq!(variables["assigned_task_id"], json!("task-example"));

    let task_skills = vec!["assigned".to_owned()];
    facts.task_additional_skills = Some(&task_skills);
    let variables = build_initial_variables(&defaults, &facts);
    assert_eq!(variables["additional_skills"], json!(["assigned"]));

    facts.task_additional_skills = Some(&[]);
    let variables = build_initial_variables(&defaults, &facts);
    assert_eq!(variables["additional_skills"], json!([]));
}
