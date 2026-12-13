use gobby_core::mcp::{ToolDefinition, ToolFamily, ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

pub(crate) fn family() -> Box<dyn ToolFamily> {
    Box::new(AgentTools)
}

struct AgentTools;

#[derive(Deserialize)]
struct ApplyPersonaArgs {
    agent: String,
    variables: Option<Map<String, Value>>,
    task_id: Option<String>,
}

impl JsonSchema for ApplyPersonaArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ApplyPersonaArgs".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::Schema::try_from(json!({
            "type": "object",
            "properties": {
                "agent": {"type": "string"},
                "variables": {"type": "object"},
                "task_id": {"type": "string"}
            },
            "required": ["agent"]
        }))
        .expect("valid apply_persona schema")
    }
}

impl ToolFamily for AgentTools {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby-agents",
            "Agent spawning - start, monitor, and manage subagents",
            vec![ToolDefinition::new(
                "apply_persona",
                "Switch the current session's persona prompt and skills live, preserving its seat.",
                |_, args: ApplyPersonaArgs| async move {
                    drop((args.agent, args.variables, args.task_id));
                    Ok(Value::Null)
                },
            )],
        )
    }
}
