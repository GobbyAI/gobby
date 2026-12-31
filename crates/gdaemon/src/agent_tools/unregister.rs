//! Public MCP envelope for the state-only unregister operation.

use std::sync::Arc;

use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff};
use gobby_agents::unregister_run::{Unregistered, unregister_run};
use gobby_core::mcp::ToolDefinition;
use gobby_core::postgres_pool::Pool;
use gobby_runtime::managed::ManagedCredentials;
use gobby_sessions::mutate::StatusSink;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::lifecycle::stop::control::StopControl;

#[derive(Clone)]
pub(super) struct Runtime {
    pub pool: Arc<Pool>,
    pub sessions: StatusSink,
    pub stop: StopControl,
    pub delivery: Arc<dyn CompletionDelivery>,
    pub credentials: Option<Arc<ManagedCredentials>>,
    /// Run terminal IDs held by unsettled spawn attempts, supplied by the spawn owner.
    pub held_terminals: Vec<Uuid>,
}

#[derive(Deserialize, JsonSchema)]
struct Arguments {
    run_id: String,
}

pub(super) fn tool(runtime: Runtime) -> ToolDefinition {
    ToolDefinition::new(
        "unregister_agent",
        "Mark an active agent run as cancelled/unregistered (internal use).",
        move |_, args: Arguments| {
            let runtime = runtime.clone();
            async move { Ok(unregister(runtime, args.run_id).await) }
        },
    )
}

async fn unregister(runtime: Runtime, reference: String) -> Value {
    let Some(hold) = runtime.stop.hold_end() else {
        return json!({"success": false, "error": "Daemon shutdown is in progress"});
    };
    let capture = runtime.pool.effective_capture().apart();
    tokio::spawn(capture.scope(async move {
        let _hold = hold;
        match unregister_run(
            &runtime.pool,
            runtime.sessions,
            &reference,
            &runtime.held_terminals,
        )
        .await
        {
            Ok(Unregistered::Refused(answer)) => answer,
            Ok(Unregistered::Changed(run)) => {
                if let Some(credentials) = runtime.credentials
                    && credentials
                        .revoke(run, None, "agent-run-cancelled")
                        .await
                        .is_err()
                {
                    tracing::warn!(run_id = %run, "managed credential revocation failed");
                }
                deliver(runtime.delivery.as_ref(), run).await;
                json!({"success": true, "message": format!("Unregistered agent {run}")})
            }
            Ok(Unregistered::Existing { run, status }) => {
                if matches!(
                    status.as_str(),
                    "success" | "error" | "timeout" | "cancelled"
                ) {
                    deliver(runtime.delivery.as_ref(), run).await;
                }
                json!({
                    "success": true,
                    "message": format!("Agent {run} already in status {status}"),
                })
            }
            Err(_) => unavailable(),
        }
    }))
    .await
    .unwrap_or_else(|_| unavailable())
}

async fn deliver(delivery: &dyn CompletionDelivery, run_id: Uuid) {
    let _ = delivery
        .deliver_completion(CompletionHandoff::Existing {
            run_id,
            message: None,
        })
        .await;
}

fn unavailable() -> Value {
    json!({"success": false, "error": "Agent run could not be unregistered"})
}
