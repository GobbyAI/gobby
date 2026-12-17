use std::sync::Arc;

use gobby_core::mcp::{ToolDefinition, ToolError};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::hubs::HubReads;

pub(super) fn tools(hubs: &Arc<HubReads>) -> [ToolDefinition; 2] {
    let listing = Arc::clone(hubs);
    let searching = Arc::clone(hubs);
    [
        ToolDefinition::from_input_schema(
            "list_hubs",
            "List all configured skill hubs. Returns hub names and types.",
            json!({"type":"object", "properties":{}, "required":[]}),
            move |_, _| {
                let hubs = Arc::clone(&listing);
                async move {
                    let entries = hubs.list(false);
                    Ok(json!({"success":true, "count":entries.len(), "hubs":entries}))
                }
            },
        ).read_only(true),
        ToolDefinition::from_input_schema(
            "search_hub",
            "Search for skills across configured hubs. Returns ranked results from all or specific hubs.",
            json!({
                "type":"object",
                "properties": {
                    "query": {"type":"string"},
                    "hub_name": {"type":["string", "null"]},
                    "limit": {"type":"integer", "default":20},
                },
                "required":["query"],
            }),
            move |_, value| {
                let hubs = Arc::clone(&searching);
                async move { search(&hubs, value).await }
            },
        ).read_only(true),
    ]
}

#[derive(Deserialize)]
struct SearchArgs {
    query: String,
    hub_name: Option<String>,
    limit: Option<i64>,
}

async fn search(hubs: &HubReads, value: Value) -> Result<Value, ToolError> {
    let args: SearchArgs = serde_json::from_value(value)
        .map_err(|_| ToolError::InvalidArguments("Invalid hub search arguments".to_owned()))?;
    let query = args.query.trim();
    if query.is_empty() {
        return Ok(json!({"success":false, "error":"Query is required and cannot be empty"}));
    }
    let mut result = hubs
        .search(query, args.hub_name, args.limit.unwrap_or(20))
        .await;
    result["success"] = json!(true);
    Ok(result)
}
