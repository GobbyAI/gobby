//! Agent-level restrictions applied before the step's tool policy.

use std::borrow::Cow;

use gobby_runtime::pystr;
use serde_json::{Map, Value};

use crate::condition::value::{Value as PythonValue, str_value};
use crate::event::SessionSource;
use crate::normalize::tool_input_error;

use super::driver::DriverError;
use super::lifecycle::{
    EnforcementDenial, EnforcementInput, agent_context_key, gobby_proxy_suffix, is_gobby_call_tool,
    truthy,
};
use super::pass::GATE_HEADER;

const GOBBY_PREFIX: &str = "mcp__gobby__";
const SET_VARIABLE_TOOL: &str = "mcp__gobby__set_variable";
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
const DISCOVERY_TOOLS: &[&str] = &[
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
// reserved_variables.py:26-90. Workspace names also match the reserved prefix.
const RESERVED_VARIABLES: &[&str] = &[
    "_agent_type",
    "project_policy",
    "_authored_merge_commits",
    "_block_reasons_shown",
    "_handoff_turn_end_pending",
    "_agent_srt_socket_root",
    "consecutive_tool_blocks",
    "contested_terminal_expiry",
    "handoff_compact_continue_pending",
    "handoff_pull_pending",
    "native_terminal_hosted",
    "operator_claim_hold",
    "operator_dirty_path_approvals",
    "session_dirty_file_checkouts",
    "session_dirty_files",
    "session_unclaimed_edits",
    "git_operation_ownership",
    "_memory_task_review_records",
    "_memory_pending_task_reviews",
    "_memory_review_stop_delivered",
    "task_edited_file_checkouts",
    "grok_pending_briefing",
    "grok_pending_delivery",
    "grok_pending_turn_context",
    "listed_servers",
    "max_consecutive_blocked_tool_attempts",
    "open_tool_errors",
    "servers_listed",
    "step_workflow_complete",
    "_agent_early_exit_step",
    "tool_block_pending",
    "turn_interrupt_initiated",
    "unlocked_tools",
    "_agent_blocked_tools",
    "_agent_blocked_mcp_tools",
    "is_subagent",
    "subagent_count",
    "is_spawned_agent",
];
const RESERVED_PREFIXES: &[&str] = &[
    "_agent_workspace_",
    "_last_blocked_",
    "edit_write_",
    "enforce_",
];
const AGENT_GUIDANCE: &str = "\nAbandon this call and continue with an operation permitted by the agent definition. Do not retry the same denied target. Repeating an identical denial three times ends an autonomous run in a terminal blocked state.";

/// Check the restrictions that can be decided from the event and live variables.
pub fn check(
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
    if native_variable && let Some(reason) = native_variable_refusal(input, tool_input)? {
        return Ok(Some(denial("native-variable-authority", &reason)));
    }
    if let Some(name) = reserved_write(tool_input, native_variable, mcp_tool_name)? {
        return Ok(Some(denial(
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
    if native_variable {
        // The remaining cases require the authenticated caller's stored capabilities.
        return Err(DriverError::SeamUnavailable);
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
            &agent,
            &format!("Tool '{tool_name}' is blocked for the '{agent}' agent."),
        )));
    }
    if !proxy
        || blocked_mcp.is_empty()
        || matches!(tool_name, "ToolSearch" | "search_tool")
        || canonical.strip_prefix(GOBBY_PREFIX).is_some_and(|suffix| {
            DISCOVERY_TOOLS.contains(&suffix) || INFRASTRUCTURE_TOOLS.contains(&suffix)
        })
    {
        return Ok(None);
    }
    if tool_input_error(input.data).is_some() {
        let agent = agent()?;
        return Ok(Some(agent_denial(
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
    if blocked_mcp.iter().any(|pattern| {
        *pattern == target
            || pattern
                .strip_suffix('*')
                .is_some_and(|prefix| prefix.ends_with(':') && target.starts_with(prefix))
    }) {
        let agent = agent()?;
        return Ok(Some(agent_denial(
            &agent,
            &format!("MCP tool '{target}' is blocked for the '{agent}' agent."),
        )));
    }
    Ok(None)
}

fn native_variable_refusal(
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
    Ok(input
        .session_id
        .is_none()
        .then(|| "Native set_variable requires a resolved calling session.".to_owned()))
}

fn is_reserved(name: &str) -> bool {
    RESERVED_VARIABLES.contains(&name)
        || RESERVED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn reserved_write(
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
    let name = arguments
        .get("name")
        .filter(|value| truthy(Some(value)))
        .or_else(|| arguments.get("variable"))
        .and_then(Value::as_str)
        .filter(|name| is_reserved(name));
    Ok(name.map(str::to_owned))
}

fn inner_arguments(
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

fn canonical_tool(name: &str) -> Cow<'_, str> {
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

fn python_text(value: Option<&Value>, missing: &str) -> Result<String, DriverError> {
    let Some(value) = value else {
        return Ok(missing.to_owned());
    };
    if let Some(text) = value.as_str() {
        return Ok(text.to_owned());
    }
    let value = PythonValue::from_json(value).map_err(|_| DriverError::InputUnavailable)?;
    str_value(&value).map_err(|_| DriverError::InputUnavailable)
}

fn denial(header: &str, reason: &str) -> EnforcementDenial {
    EnforcementDenial {
        rule_name: "agent-tool-enforcement",
        reason: format!("{GATE_HEADER}[{header}]\n{reason}"),
    }
}

fn agent_denial(agent: &str, reason: &str) -> EnforcementDenial {
    denial(
        &format!("agent-enforcement:{agent}"),
        &format!("{reason}{AGENT_GUIDANCE}"),
    )
}
