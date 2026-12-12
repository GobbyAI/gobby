//! Structured facts for session handoff summaries.

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Default, Serialize)]
pub struct HandoffContext {
    pub active_gobby_task: Option<Value>,
    pub task_progress: Vec<Value>,
    pub files_modified: Vec<String>,
    pub git_commits: Vec<Value>,
    pub git_status: String,
    pub initial_goal: String,
    pub recent_activity: Vec<String>,
    pub key_decisions: Option<Vec<String>>,
    pub unresolved_errors: Vec<Value>,
    pub active_worktree: Option<Value>,
}

pub fn extract_handoff_context(_turns: &[Value], _initial_goal: Option<&str>) -> HandoffContext {
    HandoffContext::default()
}
