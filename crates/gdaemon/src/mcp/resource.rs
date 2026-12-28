use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_workflows::templates::clean_untrusted_value;
use serde::Deserialize;
use serde_json::{Value, json};

use super::external::{ExternalBackend, REFUSED};
use super::in_process::admitted_tool_project;

pub(super) struct ResourceTools(pub(super) Arc<ExternalBackend>);

#[derive(Deserialize)]
struct ResourceRead {
    server_name: String,
    resource_uri: String,
}

impl ToolFamily for ResourceTools {
    fn server(&self) -> ToolServer {
        let backend = Arc::clone(&self.0);
        let tool = ToolDefinition::from_input_schema(
            "read_mcp_resource",
            "Read resource.",
            json!({
                "type": "object",
                "required": ["server_name", "resource_uri"],
                "properties": {
                    "server_name": {"type": "string"},
                    "resource_uri": {"type": "string"}
                }
            }),
            move |context, arguments| read(Arc::clone(&backend), context, arguments),
        )
        .read_only(true);
        ToolServer::new("gobby", "Gobby daemon tools", vec![tool])
    }
}

async fn read(
    backend: Arc<ExternalBackend>,
    context: ToolContext,
    arguments: Value,
) -> Result<Value, ToolError> {
    let (project, caller) = admitted_tool_project(&context).ok_or(REFUSED)?;
    let request: ResourceRead = serde_json::from_value(arguments).map_err(|_| {
        ToolError::InvalidArguments("Expected a server name and resource URI".into())
    })?;
    let oauth_operator = matches!(
        caller,
        ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }
    );
    let result = backend
        .read_resource(
            project,
            &request.server_name,
            request.resource_uri,
            oauth_operator,
        )
        .await?;
    let (cleaned, _) =
        clean_untrusted_value(&result, false, false, true).map_err(|_| ToolError::Failed {
            code: "SERVER_ERROR".into(),
            message: "External MCP resource contains an invalid key".into(),
        })?;
    Ok(cleaned)
}
