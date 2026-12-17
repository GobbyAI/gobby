//! Dormant gobby-worktrees and gobby-clones MCP descriptors.
//!
//! The names, descriptions and input schemas are Python's, copied from the frozen contract
//! recordings into `assets/checkout_tools.json`, so each definition hashes to its recorded
//! value. Every handler fails closed as unavailable until activation maps a verified MCP
//! caller onto checkout admission.

use std::sync::LazyLock;

use gobby_core::domain_error::DomainErrorClass;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use serde_json::Value;

const SERVERS: [(&str, &str); 2] = [
    (
        "gobby-worktrees",
        "Git worktree management - create, manage, and cleanup isolated development directories",
    ),
    (
        "gobby-clones",
        "Git clone management for isolated development",
    ),
];

/// One recorded tool: its server, Python's definition and its mutation class.
struct Descriptor {
    server: String,
    name: String,
    description: String,
    input_schema: Value,
    read_only: bool,
}

static DESCRIPTORS: LazyLock<Vec<Descriptor>> = LazyLock::new(|| {
    let entries: Vec<Value> = serde_json::from_str(include_str!("../assets/checkout_tools.json"))
        .expect("the bundled checkout tool descriptors are JSON");
    entries.into_iter().map(descriptor).collect()
});

fn descriptor(mut entry: Value) -> Descriptor {
    let text = |entry: &Value, key: &str| {
        entry[key]
            .as_str()
            .unwrap_or_else(|| panic!("checkout tool descriptor {key}"))
            .to_owned()
    };
    Descriptor {
        server: text(&entry, "server"),
        name: text(&entry, "name"),
        description: text(&entry, "description"),
        read_only: entry["read_only"]
            .as_bool()
            .expect("checkout tool descriptor read_only"),
        input_schema: entry["inputSchema"].take(),
    }
}

struct Family {
    name: &'static str,
    description: &'static str,
}

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        let tools = DESCRIPTORS
            .iter()
            .filter(|descriptor| descriptor.server == self.name)
            .map(|descriptor| {
                ToolDefinition::from_input_schema(
                    &descriptor.name,
                    &descriptor.description,
                    descriptor.input_schema.clone(),
                    unavailable,
                )
                .read_only(descriptor.read_only)
            })
            .collect();
        ToolServer::new(self.name, self.description, tools)
    }
}

async fn unavailable(_: ToolContext, _: Value) -> Result<Value, ToolError> {
    Err(ToolError::Failed {
        code: DomainErrorClass::Unavailable.as_str().into(),
        message: "Checkout tools are not active".into(),
    })
}

/// The worktree and clone tool families, one per server.
pub fn families() -> Vec<Box<dyn ToolFamily>> {
    SERVERS
        .into_iter()
        .map(|(name, description)| Box::new(Family { name, description }) as Box<dyn ToolFamily>)
        .collect()
}
