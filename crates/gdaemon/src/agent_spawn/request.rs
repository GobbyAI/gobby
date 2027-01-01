use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize, Serialize, JsonSchema)]
pub(crate) struct SpawnArgs {
    pub prompt: String,
    #[serde(default = "default_agent")]
    pub agent: String,
    pub task_id: Option<String>,
    #[serde(default)]
    pub allow_closed_task: bool,
    #[serde(default = "yes")]
    pub claim: bool,
    pub checkout_mode: Option<String>,
    pub branch_name: Option<String>,
    pub base_branch: Option<String>,
    pub clone_id: Option<String>,
    pub worktree_id: Option<String>,
    #[serde(default)]
    pub cleanup_isolation_on_failure: bool,
    pub workflow: Option<String>,
    pub execution_mode: Option<String>,
    pub provider: Option<String>,
    pub resume_session_id: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub reasoning_required: Option<bool>,
    pub timeout: Option<f64>,
    pub parent_session_id: Option<String>,
    pub project_path: Option<String>,
    #[serde(default = "yes")]
    pub notify_parent_on_completion: bool,
    #[serde(default = "default_droid_mode")]
    pub droid_mode: String,
    pub extra_write_paths: Option<Vec<String>>,
    pub write_paths_reason: Option<String>,
    pub network: Option<String>,
    pub reserved_run_id: Option<String>,
    pub placement: Option<Value>,
    pub machine: Option<String>,
    pub seat_context: Option<BTreeMap<String, Option<String>>>,
}

impl SpawnArgs {
    pub(super) fn refusal(&self) -> Option<Value> {
        if self.seat_context.as_ref().is_some_and(|context| {
            context
                .keys()
                .any(|key| !matches!(key.as_str(), "worktree" | "first_job"))
        }) {
            return Some(refusal("Unknown seat_context assignment key"));
        }
        if self
            .network
            .as_deref()
            .is_some_and(|network| !matches!(network, "none" | "trusted"))
        {
            return Some(refusal("network must be 'none' or 'trusted'"));
        }
        if self.timeout.is_some_and(|timeout| timeout < 0.0) {
            return Some(refusal("timeout must not be negative"));
        }
        if self
            .checkout_mode
            .as_deref()
            .is_some_and(|mode| !matches!(mode, "none" | "worktree" | "clone"))
        {
            return Some(refusal("Invalid checkout_mode"));
        }
        if self.worktree_id.is_some() && self.clone_id.is_some() {
            return Some(refusal("Choose one existing checkout"));
        }
        if !matches!(self.droid_mode.as_str(), "exec" | "interactive") {
            return Some(refusal("Invalid droid_mode"));
        }
        None
    }
}

pub(super) fn refusal(error: impl Into<String>) -> Value {
    json!({"success": false, "error": error.into()})
}

pub(super) fn routed_refusal(code: &str, error: impl Into<String>) -> Value {
    json!({"success": false, "error_code": code, "error": error.into(), "stage": "none"})
}

/// Only a refusal on the way to another machine names its code and stage.
pub(super) fn refusal_on(remote: bool, code: &str, error: impl Into<String>) -> Value {
    if remote {
        routed_refusal(code, error)
    } else {
        refusal(error)
    }
}

fn yes() -> bool {
    true
}

fn default_agent() -> String {
    "default".into()
}

fn default_droid_mode() -> String {
    "exec".into()
}
