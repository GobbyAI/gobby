use gobby_core::postgres_pool::Transaction;
use serde_json::Value;
use uuid::Uuid;

use super::ServerRow;

#[cfg(test)]
mod tests;

/// Work to perform after a registry change commits.
#[derive(Debug, PartialEq, Eq)]
pub enum LifecycleEffect {
    None,
    Disconnect(Uuid),
    Warm { describe: bool },
}

pub fn effect(_previous: Option<&ServerRow>, _current: Option<&ServerRow>) -> LifecycleEffect {
    LifecycleEffect::None
}

/// The configuration and connection outcomes the registry consumes from Backend.
pub enum ListToolsOutcome {
    Connected(Vec<Value>),
    MissingSecrets(Vec<String>),
    AuthorizationRequired { command: String },
    Unavailable,
}

/// Fields shared by the add response and registry health reporting.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ServerHealth {
    pub connected: bool,
    pub full_tool_schemas: Vec<Value>,
    pub needs_configuration: bool,
    pub configure: Vec<String>,
}

impl From<ListToolsOutcome> for ServerHealth {
    fn from(_outcome: ListToolsOutcome) -> Self {
        Self::default()
    }
}

/// Makes one list-tools request and derives the add response from that reply.
pub async fn warm(_list_tools: impl AsyncFnOnce() -> ListToolsOutcome) -> ServerHealth {
    ServerHealth::default()
}

/// Renders and generates a description using the caller's configured AI generator.
pub async fn describe(
    _server: &ServerRow,
    _health: &ServerHealth,
    _user_template: &str,
    _system_template: &str,
    _generate: impl AsyncFnOnce(String, String) -> anyhow::Result<String>,
) -> Option<String> {
    None
}

/// Saves a generated description if the same server still has no description.
pub async fn save_description(
    _transaction: &Transaction<'_>,
    _server: &ServerRow,
    _description: &str,
) -> anyhow::Result<bool> {
    Ok(false)
}
