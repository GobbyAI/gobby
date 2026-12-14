use std::collections::{BTreeSet, VecDeque};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::condition::{helpers::is_helper, normalize};
use crate::normalize::python_source::{
    PythonSourceError,
    ast::{
        AnyNodeRef, ExprContext,
        visitor::source_order::{SourceOrderVisitor, TraversalSignal},
    },
    parse_expression,
};
use crate::registry::AgentMcpInventory;

use super::{Evaluation, array, field, step_name, trace};

const HANDLERS: [&str; 3] = ["on_mcp_before", "on_mcp_success", "on_mcp_error"];
const NATIVE_TOOLS: &[&str] = &[
    "Agent",
    "Artifact",
    "AskUserQuestion",
    "Bash",
    "BashOutput",
    "CronCreate",
    "CronDelete",
    "CronList",
    "DesignSync",
    "Edit",
    "EnterPlanMode",
    "EnterWorktree",
    "ExitPlanMode",
    "Glob",
    "Grep",
    "KillShell",
    "LS",
    "ListMcpResourcesTool",
    "Monitor",
    "MultiEdit",
    "NotebookEdit",
    "NotebookRead",
    "PushNotification",
    "Read",
    "ReadMcpResourceDirTool",
    "RemoteTrigger",
    "ReportFindings",
    "ScheduleWakeup",
    "SendMessage",
    "Skill",
    "SlashCommand",
    "Task",
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskOutput",
    "TaskStop",
    "TaskUpdate",
    "TodoRead",
    "TodoWrite",
    "ToolSearch",
    "WebFetch",
    "WebSearch",
    "Workflow",
    "Write",
    "apply_patch",
    "call_tool",
    "edit_file",
    "get_tool_schema",
    "get_variable",
    "glob",
    "google_web_search",
    "list_directory",
    "list_mcp_servers",
    "list_tools",
    "mcp_gobby_call_tool",
    "mcp_gobby_get_variable",
    "mcp_gobby_set_variable",
    "notebook_edit",
    "read_file",
    "read_many_files",
    "recommend_tools",
    "replace",
    "run_shell_command",
    "save_memory",
    "search_file_content",
    "search_tools",
    "set_variable",
    "shell",
    "todo_write",
    "update_plan",
    "view_image",
    "web_fetch",
    "write_file",
];
static MCP_NATIVE_ALIAS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^mcp__[\w-]+(?:__[\w-]+)?$").expect("MCP alias pattern"));

pub(super) fn gates(result: &mut Evaluation, owner: &str, body: &Value, inline: bool) {
    for (key, blocking, mcp) in [
        ("blocked_tools", true, false),
        ("allowed_tools", false, false),
        ("blocked_mcp_tools", true, true),
        ("allowed_mcp_tools", false, true),
    ] {
        if !blocking && !inline {
            continue;
        }
        for reference in strings(&body[key]) {
            let level = if blocking { "error" } else { "warning" };
            let consequence = if blocking {
                "the block never fires (fail-open)"
            } else {
                "the tool is never allowed"
            };
            let (code, message) = match (mcp, reference.contains(':')) {
                (true, false) => (
                    "MALFORMED_MCP_TOOL_REF",
                    format!(
                        "{owner} {key} entry '{reference}' is not 'server:tool' or 'server:*' — {consequence}"
                    ),
                ),
                (false, true) => {
                    let alternative = key.replace("_tools", "_mcp_tools");
                    let consequence = if blocking {
                        "the native-tool block never fires (fail-open)"
                    } else {
                        "the MCP tool is never allowed by this native-tool field"
                    };
                    (
                        "MCP_TOOL_REF_IN_NATIVE_GATE",
                        format!(
                            "{owner} {key} contains MCP ref '{reference}'; use {alternative} instead — {consequence}"
                        ),
                    )
                }
                (false, false)
                    if !NATIVE_TOOLS.contains(&reference)
                        && !MCP_NATIVE_ALIAS.is_match(reference) =>
                {
                    (
                        "UNKNOWN_NATIVE_TOOL",
                        format!(
                            "{owner} {key} references unknown native tool '{reference}' — {consequence}"
                        ),
                    )
                }
                _ => continue,
            };
            result.finding(
                "structure",
                level,
                code,
                message,
                json!({"owner": owner, "field": key, "ref": reference}),
            );
        }
    }
}

pub(super) fn structure(result: &mut Evaluation, workflow: &Value, steps: &[Value]) {
    let Some(initial) = steps.first() else {
        result.finding(
            "structure",
            "error",
            "NO_STEPS",
            "Workflow has no steps defined".into(),
            Value::Null,
        );
        return;
    };
    let mut names = BTreeSet::new();
    for step in steps {
        let name = step_name(step);
        if !names.insert(name) {
            result.finding(
                "structure",
                "error",
                "DUPLICATE_STEP_NAME",
                format!("Duplicate step name: '{name}'"),
                json!({"step": name}),
            );
        }
    }
    let exit = field(workflow, "exit_condition", "");
    if !exit.is_empty() {
        condition(
            result,
            exit,
            "exit_condition",
            &["current_step", "vars", "variables"],
            None,
        );
    }
    for step in steps {
        let name = step_name(step);
        unexecuted_actions(result, name, "on_enter", step);
        unexecuted_actions(result, name, "on_exit", step);
        for transition in array(&step["transitions"]) {
            let target = field(transition, "to", "");
            condition(
                result,
                field(transition, "when", ""),
                "transition",
                &["vars"],
                Some(name),
            );
            unexecuted_actions(result, name, "on_transition", transition);
            if !names.contains(target) {
                result.finding(
                    "structure",
                    "error",
                    "UNDEFINED_TRANSITION_TARGET",
                    format!("Step '{name}' transitions to undefined step '{target}'"),
                    json!({"from": name, "to": target}),
                );
            }
        }
        for handler in array(&step["on_mcp_before"]) {
            if let Some(source) = handler["when"].as_str() {
                condition(
                    result,
                    source,
                    "on_mcp_before",
                    &["vars", "variables", "tool_input"],
                    Some(name),
                );
            }
        }
        for handler in array(&step["on_mcp_success"])
            .iter()
            .chain(array(&step["on_mcp_error"]))
        {
            if let Some(source) = handler["when"].as_str() {
                condition(
                    result,
                    source,
                    "on_mcp_handler",
                    &["vars", "session_id", "tool_input", "tool_output"],
                    Some(name),
                );
            }
        }
    }
    let reachable = trace::reachable(steps);
    for step in steps {
        let name = step_name(step);
        if !reachable.contains(&name) {
            result.finding(
                "structure",
                "warning",
                "UNREACHABLE_STEP",
                format!("Step '{name}' is not reachable from the initial step"),
                json!({"step": name}),
            );
        }
    }
    for step in steps {
        let name = step_name(step);
        if array(&step["transitions"]).is_empty() && !exit.contains(name) {
            result.finding("structure", "warning", "DEAD_END_STEP", format!("Step '{name}' has no transitions and is not selected by the workflow exit condition"), json!({"step": name}));
        }
    }
    if !array(&initial["transitions"]).is_empty()
        && !steps.iter().any(|step| {
            reachable.contains(&step_name(step)) && array(&step["transitions"]).is_empty()
        })
    {
        result.finding(
            "structure",
            "warning",
            "CIRCULAR_ONLY_PATH",
            "All paths from the initial step loop without reaching a terminal step".into(),
            Value::Null,
        );
    }
    for step in steps {
        missing_failure_routes(result, step);
    }
}

fn unexecuted_actions(result: &mut Evaluation, step: &str, key: &str, owner: &Value) {
    let count = array(&owner[key]).len();
    if count != 0 {
        result.finding(
            "structure",
            "warning",
            "ACTION_NOT_EXECUTED",
            format!("Step '{step}' {key} actions are not executed by the runtime"),
            json!({"step": step, "field": key, "action_count": count}),
        );
    }
}

fn condition(
    result: &mut Evaluation,
    source: &str,
    kind: &str,
    runtime: &[&str],
    step: Option<&str>,
) {
    let parsed = normalize(source)
        .map_err(|_| "invalid syntax")
        .and_then(|normalized| {
            parse_expression(&normalized).map_err(|error| match error {
                PythonSourceError::Syntax { reason } => reason,
                _ => "invalid syntax",
            })
        });
    let mut detail = json!({"condition": source, "condition_type": kind});
    if let Some(step) = step {
        detail["step"] = json!(step);
    }
    let tree = match parsed {
        Ok(tree) => tree,
        Err(reason) => {
            detail["error"] = json!(reason);
            result.finding(
                "structure",
                "error",
                "INVALID_CONDITION_SYNTAX",
                format!("Invalid {kind} condition syntax: {reason}"),
                detail,
            );
            return;
        }
    };
    let mut loaded = BTreeSet::new();
    let mut bound = BTreeSet::new();
    let mut pending = VecDeque::from([AnyNodeRef::from(tree.expression())]);
    while let Some(node) = pending.pop_front() {
        if let AnyNodeRef::ExprName(name) = node {
            let id = name.id.as_str();
            match name.ctx {
                ExprContext::Load
                    if !runtime.contains(&id)
                        && !is_helper(id)
                        && !matches!(id, "true" | "false" | "none") =>
                {
                    loaded.insert(id);
                }
                ExprContext::Store => {
                    bound.insert(id);
                }
                _ => {}
            }
        }
        node.visit_source_order(&mut Children(&mut pending));
    }
    let unknown: Vec<_> = loaded.difference(&bound).copied().collect();
    if !unknown.is_empty() {
        detail["names"] = json!(unknown);
        let names = unknown
            .iter()
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", ");
        result.finding(
            "structure",
            "warning",
            "CONDITION_UNKNOWN_NAME",
            format!("{kind} condition references names absent from its runtime context: [{names}]"),
            detail,
        );
    }
}

struct Children<'tree, 'queue>(&'queue mut VecDeque<AnyNodeRef<'tree>>);

impl<'tree> SourceOrderVisitor<'tree> for Children<'tree, '_> {
    fn enter_node(&mut self, node: AnyNodeRef<'tree>) -> TraversalSignal {
        self.0.push_back(node);
        TraversalSignal::Skip
    }
}

fn missing_failure_routes(result: &mut Evaluation, step: &Value) {
    if step["mcp_error_policy"] == "stay" {
        return;
    }
    let targets = |key| {
        array(&step[key])
            .iter()
            .filter_map(handler_target)
            .collect::<BTreeSet<_>>()
    };
    let errors = targets("on_mcp_error");
    let name = step_name(step);
    for (server, tool) in targets("on_mcp_success").difference(&errors) {
        result.finding("semantics", "warning", "MISSING_FAILURE_ROUTE", format!("Step '{name}' handles success for MCP tool '{server}:{tool}' without an on_mcp_error route or stay policy"), json!({"step": name, "server": server, "tool": tool}));
    }
}

fn handler_target(handler: &Value) -> Option<(&str, &str)> {
    let server = handler["server"].as_str().filter(|name| !name.is_empty())?;
    let tool = handler["tool"].as_str().filter(|name| !name.is_empty())?;
    Some((server, tool))
}

pub(super) fn inventory(
    result: &mut Evaluation,
    owner: &str,
    agent: &Value,
    steps: &[Value],
    inventory: &AgentMcpInventory,
) {
    for step in steps {
        let name = step_name(step);
        let owner = format!("Step '{name}'");
        inventory_gates(
            result,
            &owner,
            step,
            "allowed_mcp_tools",
            "warning",
            inventory,
        );
        inventory_gates(
            result,
            &owner,
            step,
            "blocked_mcp_tools",
            "error",
            inventory,
        );
        for key in HANDLERS {
            for (server, tool) in array(&step[key]).iter().filter_map(handler_target) {
                let reference = format!("{server}:{tool}");
                let mut detail = json!({"step": name, "server": server, "ref": reference});
                let message = if !inventory.servers.contains(server) {
                    format!("Step '{name}' handler references unknown server '{server}'")
                } else if inventory
                    .tools
                    .get(server)
                    .is_some_and(|tools| !tools.contains(tool))
                {
                    detail["tool"] = json!(tool);
                    format!("Step '{name}' handler references unknown tool '{reference}'")
                } else {
                    continue;
                };
                result.finding(
                    "semantics",
                    "warning",
                    "UNKNOWN_MCP_HANDLER_TARGET",
                    message,
                    detail,
                );
            }
        }
    }
    inventory_gates(
        result,
        owner,
        agent,
        "blocked_mcp_tools",
        "error",
        inventory,
    );
}

fn inventory_gates(
    result: &mut Evaluation,
    owner: &str,
    body: &Value,
    key: &str,
    level: &'static str,
    inventory: &AgentMcpInventory,
) {
    for reference in strings(&body[key]) {
        let Some((server, tool)) = reference.split_once(':') else {
            continue;
        };
        let mut detail = json!({"owner": owner, "server": server, "ref": reference});
        let (code, message) = if !inventory.servers.contains(server) {
            (
                "UNKNOWN_MCP_SERVER",
                format!("{owner} {key} references unknown server '{server}'"),
            )
        } else if !matches!(tool, "" | "*")
            && inventory
                .tools
                .get(server)
                .is_some_and(|tools| !tools.contains(tool))
        {
            detail["tool"] = json!(tool);
            (
                "UNKNOWN_MCP_TOOL",
                format!("{owner} {key} references unknown tool '{reference}'"),
            )
        } else {
            continue;
        };
        result.finding("semantics", level, code, message, detail);
    }
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    array(value).iter().filter_map(Value::as_str)
}
