use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Actor, Operation, Service, Surface, authorize, validate};

pub(crate) struct ManagementTools(pub(crate) Service);

impl ToolFamily for ManagementTools {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby",
            "Gobby daemon tools",
            vec![
                self.tool(
                    "list_mcp_servers",
                    "List visible MCP servers and their connection states.",
                    Operation::List,
                    json!({"type": "object", "properties": {}}),
                ).read_only(true),
                self.tool(
                    "add_mcp_server",
                    "Add an MCP server to the registry.",
                    Operation::Add,
                    json!({
                        "type": "object", "required": ["name"],
                        "properties": {
                            "name": {"type": "string"}, "transport": {"type": ["string", "null"]},
                            "url": {"description": "HTTP server URL"},
                            "command": {"description": "Stdio executable"},
                            "args": {"description": "List of stdio arguments"},
                            "env": {"description": "Environment variables mapped to secret references"},
                            "headers": {"description": "HTTP headers mapped to secret references"},
                            "enabled": {"type": "boolean"}, "template": {"type": ["string", "null"]},
                            "values": {"description": "Template parameter values"}, "scope": {"type": ["string", "null"]}
                        }
                    }),
                ),
                self.tool(
                    "import_mcp_server",
                    "Import MCP servers from a project or preview a GitHub configuration.",
                    Operation::Import,
                    json!({
                        "type": "object",
                        "properties": {
                            "from_project": {"type": ["string", "null"]},
                            "github_url": {"type": ["string", "null"]},
                            "query": {"type": ["string", "null"]},
                            "servers": {"type": ["array", "null"], "items": {"type": "string"}}
                        }
                    }),
                ),
                self.tool(
                    "remove_mcp_server",
                    "Remove an MCP server from the registry.",
                    Operation::Remove,
                    json!({
                        "type": "object", "required": ["name"],
                        "properties": {"name": {"type": "string"}, "scope": {"type": ["string", "null"]}}
                    }),
                ),
            ],
        )
    }
}

impl ManagementTools {
    fn tool(
        &self,
        name: &'static str,
        description: &'static str,
        operation: Operation,
        schema: Value,
    ) -> ToolDefinition {
        let service = self.0.clone();
        ToolDefinition::from_input_schema(name, description, schema, move |context, arguments| {
            call(service.clone(), operation, context, arguments)
        })
    }
}

async fn call(
    service: Service,
    operation: Operation,
    context: ToolContext,
    arguments: Value,
) -> Result<Value, ToolError> {
    let actor =
        authorize(context.caller.as_ref().and_then(Actor::tool), operation).map_err(|reply| {
            ToolError::Failed {
                code: "permission_denied".into(),
                message: reply.body["detail"]["error"]
                    .as_str()
                    .unwrap_or("MCP caller is forbidden")
                    .into(),
            }
        })?;
    let mut body = match arguments {
        Value::Object(body) => body,
        _ => return Err(ToolError::InvalidArguments("Expected an object".into())),
    };
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if let Err(reply) = validate(operation, &name, &body) {
        return Ok(as_tool_result(reply));
    }
    // Scope is selected by the verified dispatch context and the documented scope value.
    body.remove("project_id");
    let fallback = context
        .project_id
        .as_deref()
        .and_then(|id| Uuid::try_parse(id).ok());
    Ok(as_tool_result(
        service
            .execute(operation, Surface::Tool, actor, fallback, name, body)
            .await,
    ))
}

fn as_tool_result(reply: super::Reply) -> Value {
    if reply.status.is_success() {
        reply.body
    } else {
        json!({"success": false, "error": reply.body["detail"]["error"]})
    }
}
