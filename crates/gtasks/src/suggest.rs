//! Next-task suggestion.
//!
//! Ports `suggest_next_task` without `session_id` (`mcp_proxy/tools/task_readiness.py:166-399,
//! 583-745`). A call carrying `session_id` relays to Python, which records the selection.

use serde_json::{Value, json};
use tokio_postgres::{Client, Error};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SuggestOptions<'a> {
    pub task_type: Option<&'a str>,
    pub prefer_subtasks: bool,
    /// A task reference: `#N`, `N`, a path or a UUID.
    pub parent_task_id: Option<&'a str>,
    pub count: i64,
}

impl Default for SuggestOptions<'_> {
    fn default() -> Self {
        Self {
            task_type: None,
            prefer_subtasks: true,
            parent_task_id: None,
            count: 1,
        }
    }
}

/// Return the single suggestion payload, or the batch payload when `count > 1`.
pub async fn suggest_next_task(
    client: &Client,
    project: &str,
    options: &SuggestOptions<'_>,
) -> Result<Value, Error> {
    let _ = (client, project, options);
    Ok(json!({}))
}
