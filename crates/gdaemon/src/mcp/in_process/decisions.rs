use std::sync::Arc;

use gobby_ai::AiState;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Deserialize, JsonSchema)]
struct EvaluateArgs {
    #[serde(rename = "state")]
    _state: Map<String, Value>,
    #[serde(rename = "questions")]
    _questions: Map<String, Value>,
}

/// The decision tools for explicit registration by their owning activation.
pub struct DecisionsFamily;

impl DecisionsFamily {
    pub const SERVER: &str = "gobby-decisions";
    pub const EVALUATE: &str = "evaluate";

    pub fn new(_ai: Arc<AiState>) -> Self {
        Self
    }
}

impl ToolFamily for DecisionsFamily {
    fn server(&self) -> ToolServer {
        let evaluate = ToolDefinition::new(
            Self::EVALUATE,
            "Answer decision questions through the configured decision service",
            |_: ToolContext, _: EvaluateArgs| async { Ok::<Value, ToolError>(Value::Null) },
        )
        .read_only(true);
        ToolServer::new(
            Self::SERVER,
            "Decision classifier over the configured decision wire",
            vec![evaluate],
        )
    }
}
