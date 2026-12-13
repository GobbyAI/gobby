//! Agent-level restrictions applied before the step's tool policy.

use std::borrow::Cow;

use gobby_runtime::pystr;
use gobby_sessions::variables::{RESERVED, RESERVED_PREFIXES};
use serde_json::{Map, Value};

use crate::condition::HelperError;
use crate::condition::helpers::sessions::{HelperQueries, Reads};
use crate::condition::helpers::spawn::capability_or_operator;
use crate::condition::rule_queries::{QueryFuture, SessionRecord};
use crate::condition::value::{Value as PythonValue, str_value};
use crate::event::SessionSource;
use crate::normalize::tool_input_error;

use super::driver::DriverError;
use super::lifecycle::{
    DenialRecord, EnforcementDenial, EnforcementInput, agent_context_key, gobby_proxy_suffix,
    is_gobby_call_tool, truthy,
};
use super::pass::GATE_HEADER;

const GOBBY_PREFIX: &str = "mcp__gobby__";
pub(super) const SET_VARIABLE_TOOL: &str = "mcp__gobby__set_variable";
const GOBBY_PROXY_TOOLS: &[&str] = &[
    "add_mcp_server",
    "call_tool",
    "get_tool_schema",
    "get_variable",
    "import_mcp_server",
    "init_project",
    "list_mcp_servers",
    "list_tools",
    "recommend_tools",
    "remove_mcp_server",
    "search_tools",
    "set_variable",
];
pub(super) const DISCOVERY_TOOLS: &[&str] = &[
    "list_mcp_servers",
    "list_tools",
    "get_tool_schema",
    "search_tools",
    "search_tool_result",
    "get_tool_result",
    "recommend_tools",
    "list_skills",
    "get_skill",
    "search_skills",
];
const INFRASTRUCTURE_TOOLS: &[&str] = &["set_variable", "get_variable"];
const WORKSPACE_VARIABLES: &[&str] = &[
    "_agent_workspace_dir",
    "_agent_workspace_epic_dir",
    "_agent_workspace_persistent",
    "_agent_workspace_definition",
];
const WRITE_SESSION_VARIABLES: &str = "write_session_variables";
/// The narrower grant: the caller's own step phase only.
const WRITE_OWN_STEP_PHASE: &str = "write_own_step_phase";
const AGENT_GUIDANCE: &str = "\nAbandon this call and continue with an operation permitted by the agent definition. Do not retry the same denied target. Repeating an identical denial three times ends an autonomous run in a terminal blocked state.";

/// The stored state a native variable write is judged on.
pub trait AuthorityQueries: HelperQueries + Send {
    /// Whether a queued, pending or running agent run names the session as its child, or the
    /// session's step instance is enabled (`idle_declaration.py:82-90`).
    fn holds_seat<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool>;
}

/// Check the agent-level restrictions. Only a native variable write reads stored state.
pub async fn check(
    queries: &mut (impl AuthorityQueries + ?Sized),
    input: EnforcementInput<'_>,
    base_merge_write: bool,
) -> Result<Option<EnforcementDenial>, DriverError> {
    let tool_name = input
        .data
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let tool_input = input.data.get("tool_input").and_then(Value::as_object);
    let mcp_tool = tool_input.and_then(|args| args.get("tool_name"));
    let mcp_server = tool_input.and_then(|args| args.get("server_name"));
    let mcp_tool_name = mcp_tool.and_then(Value::as_str);
    let canonical = canonical_tool(tool_name);
    let native_variable = canonical == SET_VARIABLE_TOOL;

    // Native variable authority precedes the general runtime-variable restriction.
    if native_variable
        && let Some(reason) = native_variable_refusal(queries, input, tool_input).await?
    {
        return Ok(Some(denial(
            "native-variable-authority",
            call_target(&canonical, tool_input)?,
            "native-variable-authority",
            &reason,
        )));
    }
    if let Some(name) = reserved_write(tool_input, native_variable, mcp_tool_name)? {
        return Ok(Some(denial(
            "agent-runtime-variable",
            call_target(&canonical, tool_input)?,
            "workflow-runtime-variable",
            &format!(
                "Variable '{name}' is managed by the workflow runtime.\n\
                 Abandon only this write to variable '{name}'; set_variable remains available \
                 for other permitted variables. Continue with an allowed operation and do not \
                 retry this variable write. Repeating an identical denial three times ends an \
                 autonomous run in a terminal blocked state."
            ),
        )));
    }

    let proxy = is_gobby_call_tool(tool_name);
    let operator_tool = input.tool_classes.is_operator_tool(mcp_tool_name);
    let mcp_key = || -> Result<String, DriverError> {
        Ok(format!(
            "{}:{}",
            python_text(mcp_server, "")?,
            python_text(mcp_tool, "")?
        ))
    };
    if proxy
        && operator_tool
        && (!agent_context_key(input.data).is_empty()
            || (input.event.source != SessionSource::Claude
                && truthy(input.variables.get("is_subagent"))))
    {
        let target = mcp_key()?;
        return Ok(Some(denial(
            "agent-operator-tool-block",
            mcp_target(&target),
            "operator-tool-enforcement",
            &format!(
                "MCP tool '{target}' is blocked for subagents: terminal control belongs to the \
                 session that spawned them.\n\
                 Use gobby-agents:send_message for cross-session coordination. Do not retry this \
                 call; repeating an identical denial three times ends an autonomous run in a \
                 terminal blocked state."
            ),
        )));
    }

    let blocked_tools = block_list(input.variables.get("_agent_blocked_tools"))?;
    let blocked_mcp = block_list(input.variables.get("_agent_blocked_mcp_tools"))?;
    let agent = || python_text(input.variables.get("_agent_type"), "unknown");
    if blocked_tools
        .iter()
        .any(|name| canonical_tool(name) == canonical)
        && !(base_merge_write && matches!(canonical.as_ref(), "Edit" | "Write"))
    {
        let agent = agent()?;
        return Ok(Some(agent_denial(
            "agent-native-tool-block",
            tool_target(&canonical),
            &agent,
            &format!("Tool '{tool_name}' is blocked for the '{agent}' agent."),
        )));
    }
    if !proxy
        || blocked_mcp.is_empty()
        || is_provider_discovery(tool_name)
        || is_open_proxy_tool(&canonical)
    {
        return Ok(None);
    }
    if tool_input_error(input.data).is_some() {
        let agent = agent()?;
        return Ok(Some(agent_denial(
            "agent-mcp-tool-block",
            tool_target(&canonical),
            &agent,
            &format!(
                "call_tool arguments arrived as undecodable JSON, so the MCP target can't be \
                 checked against the '{agent}' agent's MCP block-list."
            ),
        )));
    }
    if operator_tool
        || mcp_tool_name.is_some_and(|name| DISCOVERY_TOOLS.contains(&name))
        || !truthy(mcp_server)
        || !truthy(mcp_tool)
    {
        return Ok(None);
    }
    let target = mcp_key()?;
    if matches_target(&target, blocked_mcp) {
        let agent = agent()?;
        return Ok(Some(agent_denial(
            "agent-mcp-tool-block",
            mcp_target(&target),
            &agent,
            &format!("MCP tool '{target}' is blocked for the '{agent}' agent."),
        )));
    }
    Ok(None)
}

async fn native_variable_refusal(
    queries: &mut (impl AuthorityQueries + ?Sized),
    input: EnforcementInput<'_>,
    arguments: Option<&Map<String, Value>>,
) -> Result<Option<String>, DriverError> {
    if let Some(role) = input.variables.get("_agent_type")
        && role.as_str().is_none_or(str::is_empty)
    {
        let role = match role {
            Value::String(role) => pystr::repr(role),
            other => python_text(Some(other), "")?,
        };
        return Ok(Some(format!(
            "Native set_variable is blocked for agent definition {role}."
        )));
    }
    if let Some(name) = arguments
        .and_then(|args| args.get("name"))
        .and_then(Value::as_str)
    {
        if WORKSPACE_VARIABLES.contains(&name) {
            return Ok(Some(format!(
                "Native set_variable may not rebind the agent workspace {}.",
                pystr::repr(name)
            )));
        }
        if is_reserved(name) {
            return Ok(Some(format!(
                "Native set_variable may not change the reserved variable {}. \
                 set_variable remains available for other permitted variables.",
                pystr::repr(name)
            )));
        }
    }
    let mut reads = Reads::new(queries);
    let caller = match input.session_id {
        Some(id) => reads
            .session(&id.to_string(), None)
            .await
            .map_err(read_error)?,
        None => None,
    };
    let Some(caller) = caller else {
        return Ok(Some(
            "Native set_variable requires a resolved calling session.".to_owned(),
        ));
    };
    // A seat without its live role has lost its authority; it is never an operator.
    if !input.variables.contains_key("_agent_type")
        && reads
            .queries()
            .holds_seat(&caller.id)
            .await
            .map_err(read_error)?
    {
        return Ok(Some(
            "The calling seat has no protected active agent definition.".to_owned(),
        ));
    }
    if capability_or_operator(&mut reads, &caller.id, WRITE_SESSION_VARIABLES)
        .await
        .map_err(read_error)?
    {
        return Ok(None);
    }
    if capability_or_operator(&mut reads, &caller.id, WRITE_OWN_STEP_PHASE)
        .await
        .map_err(read_error)?
    {
        let own = is_own_step_phase_write(&mut reads, arguments, &caller).await?;
        return Ok((!own).then(|| {
            format!(
                "The calling definition for session {} may write only its own step variable \
                 'phase', at scope 'step'.",
                caller.id
            )
        }));
    }
    Ok(Some(format!(
        "The calling definition for session {} does not grant {WRITE_SESSION_VARIABLES}.",
        caller.id
    )))
}

/// Whether the write names the caller's own `phase`, at scope `step` (`idle_declaration.py:32-47`).
async fn is_own_step_phase_write(
    reads: &mut Reads<'_, impl AuthorityQueries + ?Sized>,
    arguments: Option<&Map<String, Value>>,
    caller: &SessionRecord,
) -> Result<bool, DriverError> {
    let text = |key: &str| arguments?.get(key)?.as_str();
    if text("name") != Some("phase") || text("scope") != Some("step") {
        return Ok(false);
    }
    targets_own_session(reads, arguments, caller).await
}

/// Whether the write's `session_id` names the caller's own session.
pub(super) async fn targets_own_session(
    reads: &mut Reads<'_, impl HelperQueries + Send + ?Sized>,
    arguments: Option<&Map<String, Value>>,
    caller: &SessionRecord,
) -> Result<bool, DriverError> {
    let Some(target) = arguments
        .and_then(|fields| fields.get("session_id"))
        .and_then(Value::as_str)
        .filter(|target| !target.is_empty())
    else {
        return Ok(false);
    };
    match reads.session(target, caller.project_id.as_deref()).await {
        Ok(found) => Ok(found.is_some_and(|session| session.id == caller.id)),
        // Python's ValueError: the reference names no single session.
        Err(HelperError::Exception) => Ok(false),
        Err(error) => Err(read_error(error)),
    }
}

/// A failed read refuses the call; it is never a missing session or grant.
pub(super) fn read_error(error: impl Into<HelperError>) -> DriverError {
    match error.into() {
        HelperError::Deadline | HelperError::Cancelled => DriverError::DeadlineExceeded,
        _ => DriverError::SeamUnavailable,
    }
}

pub(super) fn is_reserved(name: &str) -> bool {
    RESERVED.contains(&name)
        || RESERVED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

pub(super) fn reserved_write(
    input: Option<&Map<String, Value>>,
    native: bool,
    mcp_tool: Option<&str>,
) -> Result<Option<String>, DriverError> {
    let Some(input) = input else {
        return Ok(None);
    };
    let arguments = if mcp_tool == Some("set_variable") {
        inner_arguments(input)?
    } else if native {
        Some(Cow::Borrowed(input))
    } else {
        None
    };
    let Some(arguments) = arguments else {
        return Ok(None);
    };
    let name = variable_name(&arguments)
        .and_then(Value::as_str)
        .filter(|name| is_reserved(name));
    Ok(name.map(str::to_owned))
}

/// The variable a write names, under either key.
fn variable_name(arguments: &Map<String, Value>) -> Option<&Value> {
    ["name", "variable"]
        .into_iter()
        .filter_map(|key| arguments.get(key))
        .find(|value| truthy(Some(value)))
}

/// What a write to a named variable is counted by.
pub(super) fn variable_target(
    arguments: &Map<String, Value>,
) -> Result<Option<String>, DriverError> {
    let Some(name) = variable_name(arguments) else {
        return Ok(None);
    };
    let name = python_text(Some(name), "")?;
    Ok(Some(format!("variable:{}", pystr::casefold(&name))))
}

/// What a call of the `server:tool` target is counted by.
pub(super) fn mcp_target(key: &str) -> String {
    format!("mcp:{}", pystr::casefold(key))
}

/// What a call of the canonical tool is counted by.
pub(super) fn tool_target(canonical: &str) -> String {
    format!("tool:{}", pystr::casefold(canonical))
}

/// What a call is counted by when its MCP target is left out: the variable a native write names,
/// or else the tool (`enforcement_checks.py:900-919`).
pub(super) fn call_target(
    canonical: &str,
    input: Option<&Map<String, Value>>,
) -> Result<String, DriverError> {
    let variable = match input {
        Some(input) if canonical == SET_VARIABLE_TOOL => variable_target(input)?,
        _ => None,
    };
    Ok(variable.unwrap_or_else(|| tool_target(canonical)))
}

pub(super) fn inner_arguments(
    input: &Map<String, Value>,
) -> Result<Option<Cow<'_, Map<String, Value>>>, DriverError> {
    let arguments = match (input.get("arguments"), input.get("args")) {
        (None, None) if !(input.contains_key("server_name") && input.contains_key("tool_name")) => {
            Some(Cow::Borrowed(input))
        }
        (Some(arguments), Some(args)) if !arguments.is_null() && !args.is_null() => None,
        (arguments, args) => match arguments.filter(|value| !value.is_null()).or(args) {
            Some(Value::String(text)) => {
                let decoded: Value =
                    serde_json::from_str(text).map_err(|_| DriverError::InputUnavailable)?;
                match decoded {
                    Value::Object(fields) => Some(Cow::Owned(fields)),
                    _ => None,
                }
            }
            Some(Value::Object(fields)) => Some(Cow::Borrowed(fields)),
            _ => None,
        },
    };
    Ok(arguments)
}

/// A provider's own tool catalog, which runs nothing.
pub(super) fn is_provider_discovery(tool: &str) -> bool {
    matches!(tool, "ToolSearch" | "search_tool")
}

/// A gobby proxy tool that only discovers tools or handles session variables.
pub(super) fn is_open_proxy_tool(canonical: &str) -> bool {
    canonical.strip_prefix(GOBBY_PREFIX).is_some_and(|suffix| {
        DISCOVERY_TOOLS.contains(&suffix) || INFRASTRUCTURE_TOOLS.contains(&suffix)
    })
}

/// Whether a pattern is the `server:tool` target, or is its `server:*`.
pub(super) fn matches_target<'a>(
    target: &str,
    patterns: impl IntoIterator<Item = &'a str>,
) -> bool {
    patterns.into_iter().any(|pattern| {
        pattern == target
            || pattern
                .strip_suffix('*')
                .is_some_and(|prefix| prefix.ends_with(':') && target.starts_with(prefix))
    })
}

pub(super) fn canonical_tool(name: &str) -> Cow<'_, str> {
    if name.starts_with(GOBBY_PREFIX) {
        return Cow::Borrowed(name);
    }
    let suffix =
        gobby_proxy_suffix(name).or_else(|| GOBBY_PROXY_TOOLS.contains(&name).then_some(name));
    match suffix {
        Some(suffix) => Cow::Owned(format!("{GOBBY_PREFIX}{suffix}")),
        None => Cow::Borrowed(name),
    }
}

fn block_list(value: Option<&Value>) -> Result<Vec<&str>, DriverError> {
    let Some(value) = value.filter(|value| truthy(Some(value))) else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .and_then(|items| items.iter().map(Value::as_str).collect())
        .ok_or(DriverError::InputUnavailable)
}

pub(super) fn python_text(value: Option<&Value>, missing: &str) -> Result<String, DriverError> {
    let Some(value) = value else {
        return Ok(missing.to_owned());
    };
    if let Some(text) = value.as_str() {
        return Ok(text.to_owned());
    }
    let value = PythonValue::from_json(value).map_err(|_| DriverError::InputUnavailable)?;
    str_value(&value).map_err(|_| DriverError::InputUnavailable)
}

fn denial(rule: &'static str, target: String, header: &str, reason: &str) -> EnforcementDenial {
    EnforcementDenial {
        rule_name: "agent-tool-enforcement",
        reason: format!("{GATE_HEADER}[{header}]\n{reason}"),
        record: DenialRecord {
            rule,
            target,
            mcp_key: None,
        },
    }
}

fn agent_denial(
    rule: &'static str,
    target: String,
    agent: &str,
    reason: &str,
) -> EnforcementDenial {
    denial(
        rule,
        target,
        &format!("agent-enforcement:{agent}"),
        &format!("{reason}{AGENT_GUIDANCE}"),
    )
}
