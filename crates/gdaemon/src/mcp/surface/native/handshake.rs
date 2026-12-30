use std::sync::OnceLock;

use serde_json::{Value, json};

use crate::mcp::guards::negotiate;

const PROMPT: &str = include_str!("../../../../../gmcp/assets/progressive-discovery.md");
const STDIO_TOOLS: &str = include_str!("../../../../../gmcp/contracts/tools_list.v1.json");
const HTTP_ORDER: &[&str] = &[
    "status",
    "list_mcp_servers",
    "call_tool",
    "list_tools",
    "get_tool_schema",
    "read_mcp_resource",
    "add_mcp_server",
    "remove_mcp_server",
    "import_mcp_server",
    "recommend_tools",
    "search_tools",
    "set_variable",
    "get_variable",
];

pub(super) fn initialize(body: &[u8]) -> Option<Value> {
    let message: Value = serde_json::from_slice(body).ok()?;
    let params = message.get("params")?.as_object()?;
    let offer = params.get("protocolVersion")?.as_str()?;
    params.get("capabilities")?.as_object()?;
    let client = params.get("clientInfo")?.as_object()?;
    client.get("name")?.as_str()?;
    client.get("version")?.as_str()?;
    let instructions = PROMPT
        .strip_prefix("---")
        .and_then(|rest| rest.split_once("---").map(|(_, body)| body))
        .unwrap_or(PROMPT)
        .trim();
    Some(json!({
        "capabilities": {
            "experimental": {},
            "prompts": {"listChanged": false},
            "resources": {"listChanged": false, "subscribe": false},
            "tools": {"listChanged": false},
        },
        "instructions": instructions,
        "protocolVersion": negotiate(offer),
        "serverInfo": {"name": "gobby", "version": env!("CARGO_PKG_VERSION")},
    }))
}

pub(super) fn tools() -> Value {
    static TOOLS: OnceLock<Value> = OnceLock::new();
    TOOLS
        .get_or_init(|| {
            let stdio: Value = serde_json::from_str(STDIO_TOOLS)
                .expect("the bundled wrapper tool contract is JSON");
            let shared = stdio["tools"].as_array().expect("the wrapper tools array");
            let tools: Vec<_> = HTTP_ORDER
                .iter()
                .map(|name| match *name {
                    "status" => json!({
                        "name": name,
                        "description": "Get the current status of the Gobby daemon.",
                        "inputSchema": {"type": "object", "properties": {}},
                    }),
                    "read_mcp_resource" => json!({
                        "name": name,
                        "description": "Read resource.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "server_name": {"type": "string"},
                                "resource_uri": {"type": "string"},
                            },
                            "required": ["server_name", "resource_uri"],
                        },
                    }),
                    name => shared
                        .iter()
                        .find(|tool| tool["name"] == name)
                        .expect("HTTP wrapper tool in the shared contract")
                        .clone(),
                })
                .collect();
            json!({"tools": tools})
        })
        .clone()
}
