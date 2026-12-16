//! Initial session variables derived from selected spawn facts.

use serde_json::{Map, Value};

/// The already-projected local context for a spawn with a selected route.
pub struct SpawnLocalContext<'a> {
    pub route: &'a Value,
    pub observation: Option<&'a Value>,
}

/// Reasoning fields recorded when the resolution status is not `not_requested`.
pub struct SpawnVariableReasoning<'a> {
    pub requested_effort: Option<&'a str>,
    pub effective_effort: Option<&'a str>,
    pub required: bool,
    pub status: &'a str,
}

/// Selected inputs for the initial child session variables.
#[derive(Default)]
pub struct SpawnVariableFacts<'a> {
    pub local_context: Option<SpawnLocalContext<'a>>,
    pub reasoning: Option<SpawnVariableReasoning<'a>>,
    pub execution_mode: &'a str,
    pub task_id: Option<&'a str>,
    pub task_seq_num: Option<u64>,
    pub parent_session_id: &'a str,
    pub enhanced_prompt: &'a str,
    pub task_additional_skills: Option<&'a [String]>,
    pub clone_id: Option<&'a str>,
    pub worktree_id: Option<&'a str>,
    pub reused_worktree: bool,
    pub branch_name: Option<&'a str>,
    pub base_commit_sha: Option<&'a str>,
}

/// Combine factory defaults and launch-owned initial variables.
pub fn build_initial_variables(
    defaults: &Map<String, Value>,
    _facts: &SpawnVariableFacts<'_>,
) -> Map<String, Value> {
    defaults.clone()
}
