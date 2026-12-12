//! Step-level restrictions applied after the agent's tool policy
//! (`src/gobby/workflows/engine/enforcement_checks.py:543-897`).

use gobby_runtime::pystr;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::condition::helpers::sessions::{HelperQueries, Reads};
use crate::condition::rule_queries::QueryFuture;

use super::agent_tools::{
    SET_VARIABLE_TOOL, canonical_tool, inner_arguments, is_open_proxy_tool, is_provider_discovery,
    matches_target, read_error, reserved_write, targets_own_session,
};
use super::driver::DriverError;
use super::lifecycle::{EnforcementDenial, EnforcementInput, is_gobby_call_tool, truthy};
use super::pass::GATE_HEADER;

const AGENTS_SERVER: &str = "gobby-agents";
const END_RUN_TOOL: &str = "end_agent_run";
/// A poll for the result of a call already judged; it grants nothing of its own.
const NEUTRAL_NATIVE_TOOL: &str = "get_command_or_subagent_output";
const IDLE_VARIABLE: &str = "seat_idle";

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

    fn block_guidance(&self) -> String {
        format!(
            "\nThis capability is unavailable for the rest of the '{}' step. Abandon this call, \
             continue with an allowed operation, and do not retry the same blocked tool in this \
             step. Repeating an identical denial three times ends an autonomous run in a terminal \
             blocked state.",
            self.name
        )
    }
}

/// The step a session's enabled instance is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveStep {
    pub agent_name: String,
    pub rules: StepRules,
}

impl ActiveStep {
    fn deny(&self, detail: &str) -> StepOutcome {
        StepOutcome::Deny(EnforcementDenial {
            rule_name: "step-tool-enforcement",
            reason: format!(
                "{GATE_HEADER}[step-enforcement:{}/{}]\n{detail}",
                self.agent_name, self.rules.name
            ),
        })
    }
}

/// The task the session's active agent run is bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundTask {
    pub id: String,
    pub project_id: String,
    pub seq_num: Option<i64>,
    pub path: Option<String>,
    /// Whether `closed_at` is set, whatever the task's status says.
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
    queries: &mut (impl StepQueries + ?Sized),
    input: EnforcementInput<'_>,
    step: &ActiveStep,
) -> Result<StepOutcome, DriverError> {
    let rules = &step.rules;
    let tool_name = input
        .data
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let tool_input = input.data.get("tool_input").and_then(Value::as_object);
    let canonical = canonical_tool(tool_name);
    if is_provider_discovery(tool_name) {
        return Ok(StepOutcome::Admit);
    }

    let native_variable = canonical == SET_VARIABLE_TOOL;
    if native_variable && let Some(name) = reserved_write(tool_input, true, None)? {
        return Ok(step.deny(&format!(
            "Variable '{name}' is managed by the step workflow runtime.\n\
             Abandon only this write to variable '{name}' in the '{}' step; set_variable remains \
             available for other permitted variables. Continue with an allowed operation and do \
             not retry this variable write. Repeating an identical denial three times ends an \
             autonomous run in a terminal blocked state.",
            rules.name
        )));
    }
    // An idle step holds native set_variable to its lists.
    let idle_write = rules.idle && native_variable;
    if !idle_write && is_open_proxy_tool(&canonical) {
        return Ok(StepOutcome::Admit);
    }

    let proxy = is_gobby_call_tool(tool_name);
    // Ending the run stays reachable through every step restriction.
    if proxy
        && let Some(call) = tool_input
        && call.get("server_name").and_then(Value::as_str) == Some(AGENTS_SERVER)
        && call.get("tool_name").and_then(Value::as_str) == Some(END_RUN_TOOL)
    {
        return end_agent_run(queries, input.session_id, call, step).await;
    }

    if let ToolList::Only(allowed) = &rules.allowed_tools
        && canonical != NEUTRAL_NATIVE_TOOL
        && !allowed.iter().any(|name| canonical_tool(name) == canonical)
        && !(idle_write && is_idle_declaration(queries, input.session_id, tool_input).await?)
    {
        return Ok(step.deny(&format!(
            "Tool '{tool_name}' is not allowed in the '{}' step.\nAllowed tools: {}{}{}",
            rules.name,
            allowed.join(", "),
            wrapper_guidance(tool_name),
            rules.block_guidance()
        )));
    }
    if rules
        .blocked_tools
        .iter()
        .any(|name| canonical_tool(name) == canonical)
    {
        return Ok(step.deny(&format!(
            "Tool '{tool_name}' is blocked in the '{}' step.{}",
            rules.name,
            rules.block_guidance()
        )));
    }
    if proxy {
        // The step's MCP lists are not judged yet, so no other proxy call is admitted.
        return Err(DriverError::SeamUnavailable);
    }
    Ok(StepOutcome::Admit)
}

/// An exit the step does not grant must list blockers, unless the run's task is closed.
async fn end_agent_run(
    queries: &mut (impl StepQueries + ?Sized),
    session_id: Option<Uuid>,
    call: &Map<String, Value>,
    step: &ActiveStep,
) -> Result<StepOutcome, DriverError> {
    let granted = match &step.rules.allowed_mcp_tools {
        ToolList::All => true,
        ToolList::Only(patterns) => matches_target(
            &format!("{AGENTS_SERVER}:{END_RUN_TOOL}"),
            patterns.iter().map(String::as_str),
        ),
    };
    if granted {
        return Ok(StepOutcome::EarlyExit(None));
    }
    let task = match session_id {
        Some(id) => queries
            .bound_task(&id.to_string())
            .await
            .map_err(read_error)?,
        None => None,
    };
    if task.is_some_and(|task| task.closed) {
        return Ok(StepOutcome::EarlyExit(None));
    }
    let name = &step.rules.name;
    let arguments = inner_arguments(call)?;
    if truthy(arguments.as_ref().and_then(|fields| fields.get("blockers"))) {
        return Ok(StepOutcome::EarlyExit(Some(name.clone())));
    }
    Ok(step.deny(&format!(
        "An exit outside the exit step must list blockers. Call `end_agent_run` with `blockers` \
         from step '{name}'."
    )))
}

/// Whether the write declares the caller's own session idle, in session scope
/// (`idle_declaration.py:145-170`).
async fn is_idle_declaration(
    queries: &mut (impl StepQueries + ?Sized),
    session_id: Option<Uuid>,
    arguments: Option<&Map<String, Value>>,
) -> Result<bool, DriverError> {
    let (Some(id), Some(fields)) = (session_id, arguments) else {
        return Ok(false);
    };
    let declared = match fields.get("value") {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(text)) => pystr::lower(pystr::strip(text)) == "true",
        _ => false,
    };
    if !declared
        || fields.get("name").and_then(Value::as_str) != Some(IDLE_VARIABLE)
        || fields
            .get("scope")
            .is_some_and(|scope| scope.as_str() != Some("session"))
    {
        return Ok(false);
    }
    let mut reads = Reads::new(queries);
    let caller = reads
        .session(&id.to_string(), None)
        .await
        .map_err(read_error)?;
    match caller {
        Some(caller) => targets_own_session(&mut reads, arguments, &caller).await,
        None => Ok(false),
    }
}

/// Names the direct call when a denial hits an execution wrapper.
fn wrapper_guidance(tool_name: &str) -> String {
    let folded = pystr::casefold(tool_name);
    if !folded.contains("js_repl") && !folded.contains("cua_repl") {
        return String::new();
    }
    format!(
        "\nTool '{tool_name}' is an execution wrapper. Call mcp__gobby__call_tool directly instead \
         of the wrapper."
    )
}
