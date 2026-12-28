//! Initial session variables derived from selected spawn facts.

use serde_json::{Map, Value, json};

/// The already-projected local context for a spawn with a selected route.
pub struct SpawnLocalContext<'a> {
    pub route: &'a Value,
    pub observation: Option<&'a Value>,
}

/// Reasoning fields recorded when the resolution status is not `not_requested`.
#[derive(Clone, Copy)]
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
    facts: &SpawnVariableFacts<'_>,
) -> Map<String, Value> {
    let mut variables = defaults.clone();
    if let Some(context) = &facts.local_context {
        variables.insert("_local_context_route".into(), context.route.clone());
        variables.insert(
            "_local_context_observation".into(),
            context.observation.cloned().unwrap_or(Value::Null),
        );
    } else {
        variables.remove("_local_context_route");
        variables.remove("_local_context_observation");
    }
    variables.insert("execution_mode".into(), json!(facts.execution_mode));
    if let Some(reasoning) = &facts.reasoning
        && reasoning.status != "not_requested"
    {
        variables.extend([
            (
                "_requested_reasoning_effort".into(),
                json!(reasoning.requested_effort),
            ),
            (
                "_effective_reasoning_effort".into(),
                json!(reasoning.effective_effort),
            ),
            ("_reasoning_required".into(), json!(reasoning.required)),
            ("_reasoning_status".into(), json!(reasoning.status)),
        ]);
    }
    if let Some(task_id) = facts.task_id.filter(|id| !id.is_empty()) {
        let task_ref = match facts.task_seq_num {
            Some(seq) if seq != 0 => format!("#{seq}"),
            _ => task_id.to_owned(),
        };
        variables.insert("assigned_task_id".into(), Value::String(task_ref));
        variables.insert("assigned_task_uuid".into(), json!(task_id));
    }
    if variables.contains_key("assigned_task_id") {
        variables.insert("parent_session_id".into(), json!(facts.parent_session_id));
    }
    if !facts.enhanced_prompt.is_empty() {
        variables.insert("prompt".into(), json!(facts.enhanced_prompt));
    }
    let skills = match facts.task_additional_skills {
        Some(skills) => json!(skills),
        None => Value::Array(
            variables
                .get("additional_skills")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|item| item.is_string())
                .cloned()
                .collect(),
        ),
    };
    variables.insert("additional_skills".into(), skills);
    for (key, value) in [
        ("clone_id", facts.clone_id),
        ("worktree_id", facts.worktree_id),
        ("branch_name", facts.branch_name),
        ("base_commit_sha", facts.base_commit_sha),
    ] {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            variables.insert(key.into(), json!(value));
        }
    }
    if facts.reused_worktree {
        variables.insert("reused_worktree".into(), Value::Bool(true));
    }
    variables
}
