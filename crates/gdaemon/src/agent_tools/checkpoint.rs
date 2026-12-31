//! Coordinator-scoped checkpoint admission at the MCP boundary.

use std::sync::Arc;

use gobby_agents::worktree_checkpoint_admission::{CheckpointBoundary, inspect};
use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolContext, ToolDefinition};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

/// The held-checkout implementation consumes a boundary proven by this tool.
pub trait CheckpointWrite: Send + Sync {
    /// Revalidate the authority for the boundary before publishing or changing a checkout.
    fn checkpoint(&self, boundary: CheckpointBoundary) -> BoxFut<'_, Value>;
}

pub(super) struct Runtime {
    pool: Arc<Pool>,
    writer: Option<Arc<dyn CheckpointWrite>>,
}

#[derive(Deserialize, JsonSchema)]
struct Arguments {
    run_id: String,
}

impl Runtime {
    pub(super) fn new(pool: Arc<Pool>, extensions: &Extensions) -> Self {
        let writer = extensions
            .get::<Arc<dyn CheckpointWrite>>()
            .map(|writer| Arc::clone(writer.as_ref()));
        Self { pool, writer }
    }

    pub(super) fn tool(&self) -> ToolDefinition {
        let pool = Arc::clone(&self.pool);
        let writer = self.writer.clone();
        ToolDefinition::new(
            "checkpoint_agent_worktree",
            "Checkpoint the task worktree of the calling coordinator's terminal child.",
            move |context, arguments: Arguments| {
                let pool = Arc::clone(&pool);
                let writer = writer.clone();
                async move { Ok(checkpoint(&pool, writer.as_deref(), &context, &arguments).await) }
            },
        )
    }
}

async fn checkpoint(
    pool: &Pool,
    writer: Option<&dyn CheckpointWrite>,
    context: &ToolContext,
    arguments: &Arguments,
) -> Value {
    let Some(caller) = context.session_id.as_deref() else {
        return failure("session_required", "No active coordinator session context");
    };
    let Ok(caller) = caller.parse() else {
        return failure(
            "session_invalid",
            "The coordinator session reference is invalid",
        );
    };
    let boundary = match inspect(pool, caller, &arguments.run_id).await {
        Ok(Ok(boundary)) => boundary,
        Ok(Err(refusal)) => return refusal,
        Err(_) => {
            return failure(
                "checkpoint_failed",
                "Checkpoint admission could not be read",
            );
        }
    };
    let Some(writer) = writer else {
        return failure(
            "checkpoint_unavailable",
            "Task and worktree services are required",
        );
    };
    writer.checkpoint(boundary).await
}

fn failure(code: &str, error: &str) -> Value {
    json!({"success": false, "error": error, "error_code": code})
}
