use serde_json::{Map, Value as Json};

use crate::condition::helpers::{bind, paths::field};
use crate::condition::value::{Value, require_hashable, truthy};
use crate::condition::{Args, HelperError};

const ARGUMENTLESS_PROXY_TOOLS: &[&str] = &["gobby-sessions:get_handoff"];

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

pub(super) fn schema_lease_key(args: &Args) -> Result<Value, HelperError> {
    let [tool_input] = bind(args, &["tool_input"])?;
    Ok(Value::Str(lease_key(&tool_input).into()))
}

pub(crate) fn is_tool_unlocked(
    variables: &Map<String, Json>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [tool_input] = bind(args, &["ti"])?;
    let Some(Json::Array(unlocked)) = variables.get("unlocked_tools") else {
        return Ok(Value::Bool(false));
    };
    let key = lease_key(&tool_input);
    Ok(Value::Bool(
        !key.is_empty()
            && unlocked
                .iter()
                .any(|entry| entry.as_str() == Some(key.as_str())),
    ))
}

pub(super) fn is_argumentless_proxy_tool(args: &Args) -> Result<Value, HelperError> {
    let [tool_input] = bind(args, &["tool_input"])?;
    Ok(Value::Bool(
        ARGUMENTLESS_PROXY_TOOLS.contains(&lease_key(&tool_input).as_str()),
    ))
}

pub(super) fn is_discovery_tool(args: &Args) -> Result<Value, HelperError> {
    let [name] = bind(args, &["tool_name"])?;
    if let Value::Str(name) = &name {
        return Ok(Value::Bool(DISCOVERY_TOOLS.contains(&name.as_ref())));
    }
    if truthy(&name) {
        require_hashable(&name).map_err(|_| HelperError::Exception)?;
    }
    Ok(Value::Bool(false))
}

fn lease_key(tool_input: &Value) -> String {
    match (
        field(tool_input, "server_name"),
        field(tool_input, "tool_name"),
    ) {
        (Some(Value::Str(server)), Some(Value::Str(tool)))
            if !server.is_empty() && !tool.is_empty() =>
        {
            format!("{server}:{tool}")
        }
        _ => String::new(),
    }
}
