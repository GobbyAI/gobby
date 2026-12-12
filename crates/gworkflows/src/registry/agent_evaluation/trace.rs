use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde_json::{Value, json};

use super::{Evaluation, array, field, step_name};

pub(super) fn build(result: &mut Evaluation, steps: &[Value]) {
    result.step_trace = steps.iter().map(step_trace).collect();
    result.lifecycle_path = reachable(steps).into_iter().map(str::to_owned).collect();
}

pub(super) fn reachable(steps: &[Value]) -> Vec<&str> {
    let Some(initial) = steps.first() else {
        return Vec::new();
    };
    let by_name: BTreeMap<_, _> = steps.iter().map(|step| (step_name(step), step)).collect();
    let mut pending = VecDeque::from([step_name(initial)]);
    let mut visited = BTreeSet::new();
    let mut path = Vec::new();
    while let Some(name) = pending.pop_front() {
        if visited.insert(name) {
            path.push(name);
            pending.extend(
                array(&by_name[name]["transitions"])
                    .iter()
                    .map(|transition| field(transition, "to", ""))
                    .filter(|target| by_name.contains_key(target)),
            );
        }
    }
    path
}

fn step_trace(step: &Value) -> Value {
    let actions: Vec<_> = array(&step["on_enter"])
        .iter()
        .filter(|action| action.is_object())
        .map(|action| match field(action, "type", "unknown") {
            "call_mcp_tool" => format!(
                "call_mcp_tool: {}:{}",
                field(action, "server_name", "?"),
                field(action, "tool_name", "?")
            ),
            "set_variable" => format!("set_variable: {}", field(action, "name", "?")),
            action_type => action_type.to_owned(),
        })
        .collect();
    let transitions: Vec<_> = array(&step["transitions"])
        .iter()
        .map(|transition| json!({"to": transition["to"], "when": transition["when"]}))
        .collect();
    let allowed_mcp = &step["allowed_mcp_tools"];
    json!({
        "name": step_name(step),
        "description": step["description"],
        "on_enter_actions": actions,
        "allowed_tools": step["allowed_tools"],
        "blocked_tools": step["blocked_tools"],
        "allowed_mcp_tools": allowed_mcp,
        "blocked_mcp_tools": step["blocked_mcp_tools"],
        "mcp_tool_exemptions": if allowed_mcp.is_array() { &["read-only internal tools"][..] } else { &[][..] },
        "transitions": transitions,
        "on_mcp_success": handler_summaries(&step["on_mcp_success"]),
        "on_mcp_error": handler_summaries(&step["on_mcp_error"]),
    })
}

fn handler_summaries(handlers: &Value) -> Vec<String> {
    array(handlers)
        .iter()
        .filter(|handler| handler.is_object())
        .map(|handler| {
            format!(
                "{}:{} -> {}",
                field(handler, "server", "?"),
                field(handler, "tool", "?"),
                field(handler, "action", "?")
            )
        })
        .collect()
}
