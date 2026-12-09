//! Dormant rendered message entry points; implementation follows the contract tests.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolError};
use gobby_core::postgres_pool::Pool;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize, JsonSchema)]
pub struct MessageArgs {
    pub session_id: String,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
    #[serde(default = "default_full_content")]
    pub full_content: bool,
}

fn default_limit() -> i64 {
    50
}

pub(crate) fn default_full_content() -> bool {
    true
}

pub async fn get_session_messages(
    _pool: Arc<Pool>,
    _ctx: ToolContext,
    _args: MessageArgs,
) -> Result<Value, ToolError> {
    Err(ToolError::Failed {
        code: "unavailable".into(),
        message: "Session messages unavailable".into(),
    })
}
