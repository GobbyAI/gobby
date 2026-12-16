//! Initial launch snapshot for daemon-stop resume.

use serde_json::{Map, Value};

/// Launch facts supplied by preparation before any launch effects run.
pub struct ResumeLaunchFacts<'a> {
    pub provider: &'a str,
    pub model: Option<&'a str>,
    pub requested_reasoning_effort: Option<&'a str>,
    pub effective_reasoning_effort: Option<&'a str>,
    pub reasoning_required: bool,
    pub reasoning_status: &'a str,
    pub reasoning_message: Option<&'a str>,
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
    pub placement: Option<&'a Map<String, Value>>,
}

/// Build the initial versioned snapshot.
pub fn build_resume_metadata(_facts: &ResumeLaunchFacts<'_>) -> Value {
    Value::Object(Map::new())
}
