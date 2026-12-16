//! Step-level restrictions applied after the agent's tool policy
//! (`src/gobby/workflows/engine/enforcement_checks.py:543-897`).

use std::borrow::Cow;

use gobby_runtime::pystr;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::condition::helpers::sessions::{HelperQueries, Reads};
use crate::condition::rule_queries::QueryFuture;
use crate::normalize::tool_input_error;

use super::agent_tools::{
    DISCOVERY_TOOLS, SET_VARIABLE_TOOL, call_target, canonical_tool, inner_arguments,
    is_open_proxy_tool, is_provider_discovery, matches_target, mcp_target, python_text, read_error,
    reserved_write, targets_own_session, tool_target, variable_target,
};
use super::driver::{DriverError, PassProject};
use super::lifecycle::{
    DenialRecord, EnforcementDenial, EnforcementInput, is_gobby_call_tool, truthy,
};
use super::pass::{CheckoutHelpers, GATE_HEADER, HelperHost};
use super::skill_loading::refusal_text;
use super::step_handlers;

const AGENTS_SERVER: &str = "gobby-agents";
const END_RUN_TOOL: &str = "end_agent_run";
/// A poll for the result of a call already judged; it grants nothing of its own.
const NEUTRAL_NATIVE_TOOL: &str = "get_command_or_subagent_output";
const IDLE_VARIABLE: &str = "seat_idle";
pub(super) const CLAIM_TASK: &str = "gobby-tasks:claim_task";
const SEND_MESSAGE: &str = "gobby-agents:send_message";
/// Calls that keep handoff and memory duties reachable in every step
/// (`enforcement_checks.py:55-67`).
const NEUTRAL_MCP_TOOLS: &[&str] = &[
    "gobby-sessions:set_handoff",
    "gobby-sessions:get_handoff",
    "gobby-sessions:feedback",
    "gobby-memory:search_memories",
    "gobby-memory:get_memory",
    "gobby-memory:review_task_memories",
];

/// The tools a step allows: Python's `"all"`, or the declared names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ToolList {
    #[default]
    All,
    Only(Vec<String>),
}

/// What a step declares about tool calls, and what it needs before it advances.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepRules {
    pub name: String,
    pub idle: bool,
    pub allowed_tools: ToolList,
    pub blocked_tools: Vec<String>,
    pub allowed_mcp_tools: ToolList,
    pub blocked_mcp_tools: Vec<String>,
    pub on_mcp_before: Vec<Map<String, Value>>,
    pub on_mcp_success: Vec<Map<String, Value>>,
    /// The `when` condition of each transition.
    pub transitions: Vec<String>,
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

    /// `step_tool_block_guidance` (`enforcement_guidance.py:14-21`).
    fn block_guidance(&self) -> String {
        let leave = if self.name == "claim" {
            " Call gobby-tasks:claim_task to leave claim."
        } else {
            ""
        };
        format!(
            "\nThis capability is unavailable for the rest of the '{}' step.{leave} Abandon this \
             call, continue with an allowed operation, and do not retry the same blocked tool in \
             this step. Repeating an identical denial three times ends an autonomous run in a \
             terminal blocked state.",
            self.name
        )
    }
}

/// The step a session's enabled instance is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveStep {
    pub agent_name: String,
    pub rules: StepRules,
    /// The instance's variables over its definition's defaults. They take precedence over the
    /// session's.
    pub variables: Map<String, Value>,
}

impl ActiveStep {
    fn denial(&self, record: DenialRecord, detail: &str) -> EnforcementDenial {
        EnforcementDenial {
            rule_name: "step-tool-enforcement",
            reason: format!(
                "{GATE_HEADER}[step-enforcement:{}/{}]\n{detail}",
                self.agent_name, self.rules.name
            ),
            record,
        }
    }

    fn deny(&self, record: DenialRecord, detail: &str) -> StepOutcome {
        StepOutcome::Deny(self.denial(record, detail))
    }

    /// Refuse a call the step's allowlist leaves out (`enforcement_guidance.py:24-37`).
    fn deny_unlisted(
        &self,
        record: DenialRecord,
        session: &Map<String, Value>,
        detail: &str,
    ) -> StepOutcome {
        let (lead, guidance) = refusal_text(self, session);
        self.deny(
            record,
            &format!("{lead}{detail}{guidance}{}", self.rules.block_guidance()),
        )
    }

    fn deny_runtime_variable(&self, name: &str, mcp_key: Option<String>) -> StepOutcome {
        let record = DenialRecord {
            rule: "step-runtime-variable",
            target: format!("variable:{}", pystr::casefold(name)),
            mcp_key,
        };
        self.deny(
            record,
            &format!(
                "Variable '{name}' is managed by the step workflow runtime.\n\
                 Abandon only this write to variable '{name}' in the '{}' step; set_variable \
                 remains available for other permitted variables. Continue with an allowed \
                 operation and do not retry this variable write. Repeating an identical denial \
                 three times ends an autonomous run in a terminal blocked state.",
                self.rules.name
            ),
        )
    }
}

/// The record of a refusal that names no MCP target.
fn tool_record(rule: &'static str, canonical: &str) -> DenialRecord {
    DenialRecord {
        rule,
        target: tool_target(canonical),
        mcp_key: None,
    }
}

/// The record of a refused `server:tool` target, audited as the call spells it.
fn mcp_record(rule: &'static str, key: &str) -> DenialRecord {
    DenialRecord {
        rule,
        target: mcp_target(key),
        mcp_key: Some(key.to_owned()),
    }
}

/// The task the session's active agent run is bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundTask {
    pub id: String,
    pub project_id: String,
    /// The project's name while the project is live. No two live projects share a name.
    pub project_name: Option<String>,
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

    /// The ID of the task a short reference names in a project, which is given by ID or by name.
    /// `None` when the project or the task is missing.
    fn task_id<'a>(
        &'a mut self,
        reference: &'a str,
        project: &'a str,
    ) -> QueryFuture<'a, Option<String>>;
}

/// The step check's answer to one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// `clears` is the target whose denial count ends. A call that passes before the step judges
    /// it clears none.
    Admit {
        clears: Option<String>,
    },
    /// The admitted claim of the run's own task, the one admission the audit log records.
    OwnClaim {
        clears: String,
    },
    Deny(EnforcementDenial),
    /// The step's `on_mcp_before` handlers wrote variables or refused the call.
    Handled {
        mcp_key: String,
        /// Writes in order, for the instance's and the session's variables. They stand on a
        /// refusal too, and each is audited.
        writes: Vec<(String, Value)>,
        /// The target whose denial count ends, or a refusal that is audited and not counted.
        end: Result<String, EnforcementDenial>,
    },
    /// An admitted end of the agent run. `_agent_early_exit_step` takes this value: the step it
    /// left early, or null when the exit is in order.
    EarlyExit(Option<String>),
}

/// Check one call against the session's active step. `host` answers the rule helpers that a
/// before-call handler's `when` names, and `checkout` those that read the delivery's checkout.
pub async fn check(
    queries: &mut (impl StepQueries + ?Sized),
    host: &dyn HelperHost,
    checkout: Option<&mut dyn CheckoutHelpers>,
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
        return Ok(StepOutcome::Admit { clears: None });
    }

    let native_variable = canonical == SET_VARIABLE_TOOL;
    if native_variable && let Some(name) = reserved_write(tool_input, true, None)? {
        return Ok(step.deny_runtime_variable(&name, None));
    }
    // An idle step holds native set_variable to its lists.
    let idle_write = rules.idle && native_variable;
    if !idle_write && is_open_proxy_tool(&canonical) {
        return Ok(StepOutcome::Admit { clears: None });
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
        return Ok(step.deny_unlisted(
            tool_record("step-native-tool-allowlist", &canonical),
            input.variables,
            &format!(
                "Tool '{tool_name}' is not allowed in the '{}' step.\nAllowed tools: {}{}",
                rules.name,
                allowed.join(", "),
                wrapper_guidance(tool_name)
            ),
        ));
    }
    if rules
        .blocked_tools
        .iter()
        .any(|name| canonical_tool(name) == canonical)
    {
        return Ok(step.deny(
            tool_record("step-native-tool-block", &canonical),
            &format!(
                "Tool '{tool_name}' is blocked in the '{}' step.{}",
                rules.name,
                rules.block_guidance()
            ),
        ));
    }
    if proxy {
        return proxy_call(queries, host, checkout, input, tool_input, &canonical, step).await;
    }
    Ok(StepOutcome::Admit {
        clears: Some(call_target(&canonical, tool_input)?),
    })
}

/// Judge a proxy call the native lists admit (`enforcement_checks.py:698-889`).
async fn proxy_call(
    queries: &mut (impl StepQueries + ?Sized),
    host: &dyn HelperHost,
    checkout: Option<&mut dyn CheckoutHelpers>,
    input: EnforcementInput<'_>,
    call: Option<&Map<String, Value>>,
    canonical: &str,
    step: &ActiveStep,
) -> Result<StepOutcome, DriverError> {
    let rules = &step.rules;
    if tool_input_error(input.data).is_some()
        && (!rules.blocked_mcp_tools.is_empty() || rules.allowed_mcp_tools != ToolList::All)
    {
        return Ok(step.deny(
            tool_record("step-mcp-tool-unavailable-input", canonical),
            &format!(
                "call_tool arguments arrived as undecodable JSON, so the MCP target can't be \
                 checked against the '{}' step's MCP restrictions.{}",
                rules.name,
                rules.block_guidance()
            ),
        ));
    }
    let Some(call) = call else {
        return Ok(StepOutcome::Admit {
            clears: Some(tool_target(canonical)),
        });
    };
    let (server, tool) = (call.get("server_name"), call.get("tool_name"));
    let tool_name = tool.and_then(Value::as_str);
    if tool_name.is_some_and(|name| DISCOVERY_TOOLS.contains(&name))
        || input.tool_classes.is_operator_tool(tool_name)
    {
        return Ok(StepOutcome::Admit { clears: None });
    }
    // A call without a server or a tool names no target; the proxy refuses it.
    let mut mcp_key = None;
    if truthy(server) && truthy(tool) {
        let (server, tool) = (python_text(server, "")?, python_text(tool, "")?);
        let key = format!("{server}:{tool}");
        if matches_target(&key, rules.blocked_mcp_tools.iter().map(String::as_str)) {
            return Ok(step.deny(
                mcp_record("step-mcp-tool-block", &key),
                &format!(
                    "MCP tool '{key}' is blocked in the '{}' step.{}",
                    rules.name,
                    rules.block_guidance()
                ),
            ));
        }
        if key == CLAIM_TASK && claims_own_task(queries, input, call).await? {
            return Ok(StepOutcome::OwnClaim {
                clears: mcp_target(&key),
            });
        }
        if NEUTRAL_MCP_TOOLS.contains(&key.as_str())
            || (key == SEND_MESSAGE && messages_parent(call)?)
            || queries
                .is_read_only_tool(&server, &tool)
                .await
                .map_err(read_error)?
        {
            return Ok(StepOutcome::Admit { clears: None });
        }
        if let ToolList::Only(allowed) = &rules.allowed_mcp_tools
            && !matches_target(&key, allowed.iter().map(String::as_str))
        {
            return Ok(step.deny_unlisted(
                mcp_record("step-mcp-tool-allowlist", &key),
                input.variables,
                &format!(
                    "MCP tool '{key}' is not allowed in the '{}' step.\nAllowed MCP tools: {}",
                    rules.name,
                    allowed.join(", ")
                ),
            ));
        }
        mcp_key = Some(key);
    }
    if let Some(name) = reserved_write(Some(call), false, tool_name)? {
        return Ok(step.deny_runtime_variable(&name, mcp_key));
    }
    let mut writes = Vec::new();
    if let Some(key) = &mcp_key {
        // The proxy marks its second check of one call; the first ran the handlers and cleared
        // the count.
        if input.event.metadata.get("_mcp_proxy_duplicate_before_tool") == Some(&Value::Bool(true))
        {
            return Ok(StepOutcome::Admit { clears: None });
        }
        let handlers: Vec<_> = rules
            .on_mcp_before
            .iter()
            .filter(|handler| handler.get("server") == server && handler.get("tool") == tool)
            .collect();
        if !handlers.is_empty() {
            let arguments = handler_arguments(queries, input.project, call).await?;
            let run =
                step_handlers::run(&handlers, host, checkout, input, step, key, arguments).await?;
            if let Some(reason) = run.refusal {
                let record = mcp_record("step-mcp-before-handler", key);
                return Ok(StepOutcome::Handled {
                    mcp_key: key.clone(),
                    writes: run.writes,
                    end: Err(step.denial(record, &reason)),
                });
            }
            writes = run.writes;
        }
    }
    let written = match tool_name {
        Some("set_variable") => inner_arguments(call)?,
        _ => None,
    };
    let variable = match written.as_deref() {
        Some(arguments) => variable_target(arguments)?,
        None => None,
    };
    let target = variable
        .or_else(|| mcp_key.as_deref().map(mcp_target))
        .unwrap_or_else(|| tool_target(canonical));
    Ok(match mcp_key {
        Some(mcp_key) if !writes.is_empty() => StepOutcome::Handled {
            mcp_key,
            writes,
            end: Ok(target),
        },
        _ => StepOutcome::Admit {
            clears: Some(target),
        },
    })
}

/// The inner call's arguments as a handler reads them: a short `task_id` of a task tool becomes
/// the task's ID, in the wrapper's project or else the call's (`step_tool_input.py:31-64`).
async fn handler_arguments(
    queries: &mut (impl StepQueries + ?Sized),
    project: PassProject,
    call: &Map<String, Value>,
) -> Result<Map<String, Value>, DriverError> {
    let mut arguments = inner_arguments(call)?.map_or_else(Map::new, Cow::into_owned);
    if let Some((reference, project)) = handler_task_reference(project, call, &arguments)
        && let Some(id) = queries
            .task_id(reference, &project)
            .await
            .map_err(read_error)?
    {
        arguments.insert("task_id".to_owned(), id.into());
    }
    Ok(arguments)
}

pub(super) fn handler_task_reference<'a>(
    project: PassProject,
    call: &Map<String, Value>,
    arguments: &'a Map<String, Value>,
) -> Option<(&'a str, String)> {
    if call.get("server_name").and_then(Value::as_str) != Some("gobby-tasks") {
        return None;
    }
    let reference = arguments
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|text| {
            text.contains('#')
                || text.contains('.')
                || (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        })?;
    let project = match (call.get("project_id"), project) {
        (Some(named), _) if truthy(Some(named)) => named.as_str().map(str::to_owned),
        (_, PassProject::Project(id)) => Some(id.to_string()),
        (_, PassProject::GlobalOnly) => None,
    }?;
    Some((reference, project))
}

/// Whether the claim names the run's own task, free or already the caller's
/// (`enforcement_checks.py:157-204`). A short reference is read in the wrapper's project, or else
/// the call's, and counts only in that task's project. `#N` may follow that project's name.
async fn claims_own_task(
    queries: &mut (impl StepQueries + ?Sized),
    input: EnforcementInput<'_>,
    call: &Map<String, Value>,
) -> Result<bool, DriverError> {
    // Arguments that cannot be read name no task.
    let arguments = inner_arguments(call).ok().flatten();
    let reference = arguments
        .as_ref()
        .and_then(|fields| fields.get("task_id"))
        .and_then(Value::as_str)
        .filter(|reference| !reference.is_empty());
    let (Some(reference), Some(session)) = (reference, input.session_id) else {
        return Ok(false);
    };
    let session = session.to_string();
    let Some(task) = queries.bound_task(&session).await.map_err(read_error)? else {
        return Ok(false);
    };
    if task.claimed_by.is_some_and(|holder| holder != session) {
        return Ok(false);
    }
    if reference == task.id {
        return Ok(true);
    }
    let in_project = match (call.get("project_id"), input.project) {
        (Some(project), _) if truthy(Some(project)) => project.as_str().is_some_and(|project| {
            project == task.project_id || task.project_name.as_deref() == Some(project)
        }),
        (_, PassProject::Project(id)) => id.to_string() == task.project_id,
        (_, PassProject::GlobalOnly) => false,
    };
    let after_name = task
        .project_name
        .as_deref()
        .and_then(|name| reference.strip_prefix(name))
        .filter(|rest| rest.starts_with('#'));
    let number = task_number(after_name.unwrap_or(reference));
    let short =
        (number.is_some() && number == task.seq_num) || task.path.as_deref() == Some(reference);
    Ok(in_project && short)
}

/// The number in `#N` or a bare `N` (`src/gobby/storage/tasks/_id.py:59-67`). Only the form after
/// `#` may carry a sign.
fn task_number(reference: &str) -> Option<i64> {
    let digits = match reference.strip_prefix('#') {
        Some(digits) => digits,
        None if reference.bytes().all(|byte| byte.is_ascii_digit()) => reference,
        None => return None,
    };
    digits.parse::<u32>().ok().map(i64::from)
}

/// Whether the message goes to the parent, named or by default (`enforcement_checks.py:74-83`).
fn messages_parent(call: &Map<String, Value>) -> Result<bool, DriverError> {
    let arguments = inner_arguments(call)?;
    let target = arguments.as_ref().and_then(|fields| fields.get("target"));
    Ok(match target {
        None | Some(Value::Null) => true,
        Some(Value::String(target)) => {
            matches!(pystr::lower(pystr::strip(target)).as_str(), "" | "parent")
        }
        Some(_) => false,
    })
}

/// An exit the step does not grant must list blockers, unless the run's task is closed.
async fn end_agent_run(
    queries: &mut (impl StepQueries + ?Sized),
    session_id: Option<Uuid>,
    call: &Map<String, Value>,
    step: &ActiveStep,
) -> Result<StepOutcome, DriverError> {
    let key = format!("{AGENTS_SERVER}:{END_RUN_TOOL}");
    let granted = match &step.rules.allowed_mcp_tools {
        ToolList::All => true,
        ToolList::Only(patterns) => matches_target(&key, patterns.iter().map(String::as_str)),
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
    Ok(step.deny(
        mcp_record("step-end-agent-run-blockers", &key),
        &format!(
            "An exit outside the exit step must list blockers. Call `end_agent_run` with \
             `blockers` from step '{name}'."
        ),
    ))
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
