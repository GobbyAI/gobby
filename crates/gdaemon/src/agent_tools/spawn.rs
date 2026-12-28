use std::sync::Arc;

use gobby_core::mcp::{ToolDefinition, ToolError};

use crate::agent_spawn::{SpawnError, SpawnSlot, request::SpawnArgs};

pub(super) fn tool(slot: Option<Arc<SpawnSlot>>) -> ToolDefinition {
    ToolDefinition::new(
        "spawn_agent",
        "Spawn or resume an agent in a project checkout.",
        move |ctx, args: SpawnArgs| {
            let host = slot.as_ref().and_then(|slot| slot.borrow().clone());
            async move {
                let host = host.ok_or_else(|| failure(SpawnError::Unavailable))?;
                host.spawn(&ctx, args).await.map_err(failure)
            }
        },
    )
}

fn failure(error: SpawnError) -> ToolError {
    let code = match error {
        SpawnError::Unavailable => "native_spawn_unavailable",
        SpawnError::Failed => "native_spawn_failed",
    };
    ToolError::Failed {
        code: code.into(),
        message: error.to_string(),
    }
}
