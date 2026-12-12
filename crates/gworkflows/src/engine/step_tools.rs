//! Step-level restrictions applied after the agent's tool policy
//! (`src/gobby/workflows/engine/enforcement_checks.py:543-897`).

use serde_json::{Map, Value};

use crate::condition::helpers::sessions::HelperQueries;
use crate::condition::rule_queries::QueryFuture;

use super::driver::DriverError;
use super::lifecycle::{EnforcementDenial, EnforcementInput};

/// The tools a step allows: Python's `"all"`, or the declared names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ToolList {
    #[default]
    All,
    Only(Vec<String>),
}

/// What a step declares about tool calls.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepRules {
    pub name: String,
    pub idle: bool,
    pub allowed_tools: ToolList,
    pub blocked_tools: Vec<String>,
    pub allowed_mcp_tools: ToolList,
    pub blocked_mcp_tools: Vec<String>,
    pub on_mcp_before: Vec<Map<String, Value>>,
}

impl StepRules {
    /// The rules of an active step its installed definition no longer has: the seat stays
    /// restricted (`step_instances.py:45-59`).
    pub fn removed(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            allowed_tools: ToolList::Only(vec!["mcp__gobby__call_tool".to_owned()]),
            allowed_mcp_tools: ToolList::Only(Vec::new()),
            ..Self::default()
        }
    }
}

/// The step a session's enabled instance is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveStep {
    pub agent_name: String,
    pub rules: StepRules,
}

/// The task the session's active agent run is bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundTask {
    pub id: String,
    pub project_id: String,
    pub seq_num: Option<i64>,
    pub path: Option<String>,
    pub closed: bool,
    pub claimed_by: Option<String>,
}

/// The stored state a step's tool policy is judged on.
pub trait StepQueries: HelperQueries + Send {
    /// Whether an internal server registers the tool as read-only.
    fn is_read_only_tool<'a>(&'a mut self, server: &'a str, tool: &'a str)
    -> QueryFuture<'a, bool>;

    /// The task of the queued, pending or running agent run that names the session as its child.
    fn bound_task<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, Option<BoundTask>>;
}

/// The step check's answer to one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    Admit,
    Deny(EnforcementDenial),
    /// An admitted end of the agent run. `_agent_early_exit_step` takes this value: the step it
    /// left early, or null when the exit is in order.
    EarlyExit(Option<String>),
}

/// Check one call against the session's active step.
pub async fn check(
    _queries: &mut (impl StepQueries + ?Sized),
    _input: EnforcementInput<'_>,
    _step: &ActiveStep,
) -> Result<StepOutcome, DriverError> {
    Err(DriverError::SeamUnavailable)
}
