//! Public MCP envelope for the state-only unregister operation.

use std::sync::Arc;

use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff};
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_agents::unregister_run::{Unregistered, unregister_run};
use gobby_core::family::Extensions;
use gobby_core::mcp::ToolDefinition;
use gobby_core::postgres_pool::Pool;
use gobby_runtime::managed::ManagedCredentials;
use gobby_sessions::mutate::StatusSink;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::front_door::hook_execution::lanes::LaneHandles;
use crate::lifecycle::stop::control::StopControl;
use crate::periodic::unhealthy_agents::{active_terminals, held_terminals, sweep_owners};

#[derive(Clone)]
pub(super) struct Runtime {
    pool: Arc<Pool>,
    services: Option<Arc<UnregisterServices>>,
}

/// Effect ports for native unregister in a prepared daemon context.
pub struct UnregisterServices {
    pub sessions: StatusSink,
    pub stop: StopControl,
    pub delivery: Arc<dyn CompletionDelivery>,
    pub credentials: Option<Arc<ManagedCredentials>>,
    pub machine: Uuid,
    pub occupancy: Option<Arc<SpawnOccupancy>>,
    pub worker: Option<crate::lifecycle::worker_ops::WorkerOps>,
}

impl Runtime {
    pub(super) fn new(pool: Arc<Pool>, extensions: &Extensions) -> Self {
        let services = extensions
            .get::<UnregisterServices>()
            .or_else(|| UnregisterServices::for_daemon(extensions).map(Arc::new));
        Self { pool, services }
    }
}

impl UnregisterServices {
    fn for_daemon(services: &Extensions) -> Option<Self> {
        let handles = services.get::<LaneHandles>()?;
        Some(Self {
            sessions: gobby_sessions::status_sink_from(
                Arc::clone(&handles.publisher),
                Some(Arc::clone(&handles.status)),
                Some(Arc::clone(&handles.activity)),
            ),
            stop: handles.stop.clone(),
            delivery: Arc::clone(services.get::<Arc<dyn CompletionDelivery>>()?.as_ref()),
            credentials: services.get(),
            machine: handles.hub,
            occupancy: services.get(),
            worker: Some(handles.worker_ops.as_ref().clone()),
        })
    }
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
    let Some(services) = runtime.services else {
        return unavailable();
    };
    let Some(hold) = services.stop.hold_end() else {
        return json!({"success": false, "error": "Daemon shutdown is in progress"});
    };
    let capture = runtime.pool.effective_capture().apart();
    tokio::spawn(capture.scope(async move {
        let _hold = hold;
        let Ok(terminals) = active_terminals(&runtime.pool, services.machine).await else {
            return unavailable();
        };
        let owners = sweep_owners(services.worker.clone(), services.occupancy.clone());
        let held = held_terminals(owners.as_ref(), &terminals).await;
        match unregister_run(
            &runtime.pool,
            Arc::clone(&services.sessions),
            &reference,
            &held,
        )
        .await
        {
            Ok(Unregistered::Refused(answer)) => answer,
            Ok(Unregistered::Changed(run)) => {
                if let Some(credentials) = &services.credentials
                    && credentials
                        .revoke(run, None, "agent-run-cancelled")
                        .await
                        .is_err()
                {
                    tracing::warn!(run_id = %run, "managed credential revocation failed");
                }
                deliver(services.delivery.as_ref(), run).await;
                json!({"success": true, "message": format!("Unregistered agent {run}")})
            }
            Ok(Unregistered::Existing { run, status }) => {
                if matches!(
                    status.as_str(),
                    "success" | "error" | "timeout" | "cancelled"
                ) {
                    deliver(services.delivery.as_ref(), run).await;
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
