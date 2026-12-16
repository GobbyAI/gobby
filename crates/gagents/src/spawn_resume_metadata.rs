//! Initial launch snapshot for daemon-stop resume.

use serde_json::{Map, Value, json};

const RESUME_METADATA_VERSION: u8 = 1;

/// Launch facts supplied by preparation before any launch effects run.
pub struct ResumeLaunchFacts<'a> {
    pub provider: &'a str,
    pub model: Option<&'a str>,
    pub requested_reasoning_effort: Option<&'a str>,
    pub effective_reasoning_effort: Option<&'a str>,
    pub reasoning_required: bool,
    pub reasoning_status: &'a str,
    pub reasoning_message: Option<&'a str>,
    /// The normalized sandbox configuration from spawn preparation.
    pub sandbox_config: &'a Map<String, Value>,
    pub cwd: &'a str,
    pub project_id: &'a str,
    pub project_path: &'a str,
    pub parent_session_id: &'a str,
    pub checkout_mode: &'a str,
    pub worktree_id: Option<&'a str>,
    pub clone_id: Option<&'a str>,
    pub branch_name: Option<&'a str>,
    pub base_branch: &'a str,
    pub base_commit_sha: Option<&'a str>,
    pub task_id: Option<&'a str>,
    pub task_ref: Option<&'a str>,
    pub stage_name: Option<&'a str>,
    pub agent_slug: Option<&'a str>,
    pub workflow: Option<&'a str>,
    pub initial_variables: &'a Map<String, Value>,
    pub prewarm_pre_commit_store: bool,
    /// The validated placement of a placed launch.
    pub placement: Option<&'a Map<String, Value>>,
}

/// Build the Python-compatible version 1 snapshot before launch enrichment.
pub fn build_resume_metadata(facts: &ResumeLaunchFacts<'_>) -> Value {
    let mut snapshot = json!({
        "version": RESUME_METADATA_VERSION,
        "provider": facts.provider,
        "model": facts.model,
        "requested_reasoning_effort": facts.requested_reasoning_effort,
        "effective_reasoning_effort": facts.effective_reasoning_effort,
        "reasoning_required": facts.reasoning_required,
        "reasoning_status": facts.reasoning_status,
        "reasoning_message": facts.reasoning_message,
        "sandbox_config": facts.sandbox_config,
        "approval_mode": "auto",
        "auto_approve": true,
        "cwd": facts.cwd,
        "workspace_path": facts.cwd,
        "project_id": facts.project_id,
        "project_path": facts.project_path,
        "parent_session_id": facts.parent_session_id,
        "checkout_mode": facts.checkout_mode,
        "worktree_id": facts.worktree_id,
        "clone_id": facts.clone_id,
        "branch_name": facts.branch_name,
        "base_branch": facts.base_branch,
        "base_commit_sha": facts.base_commit_sha,
        "task_id": facts.task_id,
        "task_ref": facts.task_ref,
        "stage_name": facts.stage_name,
        "agent_slug": facts.agent_slug,
        "workflow": facts.workflow,
        "initial_variables": facts.initial_variables,
        "prewarm_pre_commit_store": facts.prewarm_pre_commit_store,
        "provider_native_session_id": null,
        "env": {},
        "sandbox_args": [],
        "sandbox_env": {},
        "config_overrides": []
    });
    if let Some(placement) = facts.placement {
        snapshot["placement"] = json!(placement);
    }
    snapshot
}
