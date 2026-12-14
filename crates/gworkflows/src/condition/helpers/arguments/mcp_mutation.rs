use crate::condition::helpers::proxy_tools::canonical_gobby_tool_name;
use crate::condition::helpers::{bind, bind_with, paths::field};
use crate::condition::value::{Value, require_hashable, truthy};
use crate::condition::{Args, HelperError};

const GIT_MUTATING_MCP_TOOLS: &[(&str, &str)] = &[
    ("gobby-worktrees", "sync_worktree"),
    ("gobby-worktrees", "merge_worktree"),
    ("gobby-worktrees", "push_branch"),
    ("gobby-clones", "sync_clone"),
    ("gobby-clones", "merge_clone"),
    ("gobby-merge", "merge_start"),
    ("gobby-merge", "merge_resolve"),
    ("gobby-merge", "merge_apply"),
    ("gobby-merge", "merge_abort"),
    ("gobby-merge", "cherry_pick_into_worktree"),
    ("gobby-merge", "merge_subset"),
];

const TASK_MUTATION_TOOLS_BY_SERVER: &[(&str, &[&str])] = &[
    (
        "gobby-tasks",
        &[
            "add_dependency",
            "add_label",
            "auto_link_commits",
            "backup_tasks",
            "claim_task",
            "release_task_claim",
            "close_task",
            "create_task",
            "delegate_task",
            "de_escalate_task",
            "delete_task",
            "escalate_task",
            "hand_off_task_claim",
            "link_commit",
            "link_task_to_session",
            "record_attestation",
            "remove_dependency",
            "remove_label",
            "reopen_task",
            "repair_closed_candidate",
            "unlink_commit",
            "update_observed_files",
            "update_task",
        ],
    ),
    ("gobby-tasks-ops", &["set_landing_freeze", "land_commit"]),
];

pub(super) fn git_mutating_mcp_call(args: &Args) -> Result<Value, HelperError> {
    let [event_data] = bind(args, &["event_data"])?;
    let server = field(&event_data, "mcp_server");
    let tool = field(&event_data, "mcp_tool");
    if let (Some(Value::Str(server)), Some(Value::Str(tool))) = (server, tool) {
        return Ok(Value::Bool(
            GIT_MUTATING_MCP_TOOLS.contains(&(server.as_ref(), tool.as_ref())),
        ));
    }
    // Python looks up the pair as a single tuple. Either element can make it unhashable.
    for field in [server, tool].into_iter().flatten() {
        require_hashable(field).map_err(|_| HelperError::Exception)?;
    }
    Ok(Value::Bool(false))
}

pub(super) fn task_mutation_requires_tasks_skill(args: &Args) -> Result<Value, HelperError> {
    let [tool_input, event_data] = bind_with(args, &["tool_input", "event_data"], 0)?;
    let event_tool = field(&event_data, "mcp_tool");
    if is_task_mutation(field(&event_data, "mcp_server"), event_tool) {
        return Ok(Value::Bool(true));
    }
    let proxy_call_or_schema = match field(&event_data, "tool_name") {
        Some(Value::Str(name)) => matches!(
            canonical_gobby_tool_name(name).as_ref(),
            "mcp__gobby__call_tool" | "mcp__gobby__get_tool_schema"
        ),
        _ => false,
    };
    let schema_lookup =
        matches!(event_tool, Some(Value::Str(name)) if name.as_ref() == "get_tool_schema");
    if !proxy_call_or_schema && !schema_lookup {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(is_task_mutation(
        field_or(&tool_input, "server_name", "server"),
        field_or(&tool_input, "tool_name", "tool"),
    )))
}

fn field_or<'a>(input: &'a Value, primary: &str, alternate: &str) -> Option<&'a Value> {
    field(input, primary)
        .filter(|value| truthy(value))
        .or_else(|| field(input, alternate))
}

fn is_task_mutation(server: Option<&Value>, tool: Option<&Value>) -> bool {
    let (Some(Value::Str(server)), Some(Value::Str(tool))) = (server, tool) else {
        return false;
    };
    TASK_MUTATION_TOOLS_BY_SERVER
        .iter()
        .any(|(name, tools)| *name == server.as_ref() && tools.contains(&tool.as_ref()))
}
