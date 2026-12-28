use gobby_sessions::approval_policy::has_readable_write_targets;
use serde_json::{Value, json};

use crate::codex_items::parse_mcp_arguments;
use crate::turn_hooks::ToolCall;

pub(super) const COMMAND: &str = "item/commandExecution/requestApproval";
pub(super) const FILE_CHANGE: &str = "item/fileChange/requestApproval";
pub(super) const ELICITATION: &str = "mcpServer/elicitation/request";
pub(super) const PERMISSIONS: &str = "item/permissions/requestApproval";

pub(super) struct Approval {
    pub(super) call: ToolCall,
    pub(super) id: String,
}

pub(super) fn command(params: &Value) -> Option<Approval> {
    if ["networkApprovalContext", "additionalPermissions"]
        .iter()
        .any(|field| params.get(*field).is_some_and(|value| !value.is_null()))
    {
        return None;
    }
    let item = identifier(&params["itemId"])?;
    let command = params["command"]
        .as_str()
        .filter(|text| !text.trim().is_empty())?;
    let id = match params.get("approvalId") {
        None | Some(Value::Null) => item.to_owned(),
        Some(value) => format!("{item}:{}", identifier(value)?),
    };
    let mut input = json!({"command":command});
    if let Some(cwd) = params.get("cwd").filter(|value| !value.is_null()) {
        input["cwd"] = cwd.as_str()?.into();
    }
    Some(Approval {
        call: ToolCall {
            name: "Bash".into(),
            input,
            tool_use_id: Some(item.into()),
        },
        id,
    })
}

pub(super) fn file_change(params: &Value, item: &Value) -> Option<Approval> {
    if params
        .get("grantRoot")
        .is_some_and(|value| !value.is_null())
    {
        return None;
    }
    let id = identifier(&params["itemId"])?;
    if item["id"].as_str() != Some(id) || item["type"] != "fileChange" {
        return None;
    }
    let mut changes = item["changes"].as_array()?.clone();
    for change in &mut changes {
        let fields = change.as_object_mut()?;
        let kind = fields.get_mut("kind")?.as_object_mut()?;
        match kind.get("type").and_then(Value::as_str) {
            Some("add" | "delete" | "update") => {}
            _ => return None,
        }
        if let Some(destination) = kind.remove("movePath") {
            if kind
                .get("move_path")
                .is_some_and(|other| other != &destination)
            {
                return None;
            }
            kind.insert("move_path".into(), destination);
        }
        if let Some(destination) = fields.remove("movePath") {
            if fields
                .get("move_path")
                .is_some_and(|other| other != &destination)
            {
                return None;
            }
            fields.insert("move_path".into(), destination);
        }
    }
    let input = json!({"changes":changes});
    if !has_readable_write_targets(input.as_object()?) {
        return None;
    }
    Some(Approval {
        call: ToolCall {
            name: "Write".into(),
            input,
            tool_use_id: Some(id.into()),
        },
        id: id.into(),
    })
}

pub(super) fn elicitation(params: &Value) -> Option<Approval> {
    if params["mode"] != "form" || params["_meta"]["codex_approval_kind"] != "mcp_tool_call" {
        return None;
    }
    let server = identifier(&params["serverName"])?;
    let message = params["message"]
        .as_str()?
        .strip_prefix("Allow Codex to run tool ")?;
    let tool: String = serde_json::from_str(message).ok()?;
    let raw_input = params["_meta"].get("tool_params")?;
    let id = match &params["_gobby_request_id"] {
        Value::String(_) | Value::Number(_) => format!("mcp:{}", params["_gobby_request_id"]),
        _ => return None,
    };
    Some(Approval {
        call: mcp_call(server, &tool, raw_input, &id)?,
        id,
    })
}

pub(super) fn mcp_call(server: &str, tool: &str, raw: &Value, id: &str) -> Option<ToolCall> {
    if tool.is_empty()
        || tool.chars().any(char::is_control)
        || server.contains("__")
        || raw.is_null()
    {
        return None;
    }
    let mut input = parse_mcp_arguments(raw)?;
    if server == "gobby" && tool == "call_tool" {
        identifier(input.get("server_name")?)?;
        identifier(input.get("tool_name")?)?;
    } else {
        input.insert("server_name".into(), server.into());
        input.insert("tool_name".into(), tool.into());
    }
    Some(ToolCall {
        name: format!("mcp__{server}__{tool}"),
        input: input.into(),
        tool_use_id: Some(id.into()),
    })
}

pub(super) fn identifier(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 512 && !id.chars().any(char::is_control))
}
