//! Dormant message search entry point; implementation follows the contract tests.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolError};
use gobby_core::postgres_pool::Pool;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::messages::default_full_content;

#[derive(Deserialize, JsonSchema)]
pub struct SearchArgs {
    pub query: String,
    pub session_id: Option<String>,
    pub project_id: Option<String>,
    pub status: Option<String>,
    pub source: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default = "default_full_content")]
    pub full_content: bool,
    pub cursor: Option<String>,
}

fn default_limit() -> i64 {
    20
}

pub async fn search_session_messages(
    _pool: Arc<Pool>,
    _ctx: ToolContext,
    _args: SearchArgs,
) -> Result<Value, ToolError> {
    Err(ToolError::Failed {
        code: "unavailable".into(),
        message: "Session message search unavailable".into(),
    })
}
