//! Daemon effects for the dormant agent mutation routes.

use std::sync::Arc;

use gobby_agents::agent_mutation_routes::{CancelError, CancelHandler, Cancelled};
use gobby_agents::node_cancel::{CallerUser, Reach};
use gobby_agents::run_process::{Processes, TERM_GRACE};
use gobby_agents::runs::AgentRunRow;
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_agents::termination_execution::{Execution, cancel_over_http};
use gobby_agents::unhealthy::process::SystemProcesses;
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use uuid::Uuid;

use crate::agent_tools::MailboxFacts;
use crate::front_door::hook_execution::lanes::LaneHandles;
use crate::lifecycle::stop::control::StopControl;
use crate::mcp::authority::verified_user_id;
use crate::nodes::run_cancel::ConnectedNodes;
use crate::run_terminal::RunTerminals;

/// Bind the mutation services for a native route context. The front door still chooses Proxy.
pub fn install(extensions: &mut Extensions, fence: WriteFence, stop: StopControl) {
    crate::periodic::acknowledged_stale_sweep::http::install(extensions, fence, stop);
    extensions.insert(CancelHandler(|context, caller, run| -> BoxFut<'_, _> {
        let user = match verified_user_id(caller) {
            Some(user) => CallerUser::Bound(user.parse().ok()),
            None => CallerUser::Unbound,
        };
        Box::pin(cancel(context, user, run))
    }));
}

async fn cancel(
    context: &FamilyContext,
    user: CallerUser,
    run: AgentRunRow,
) -> Result<Cancelled, CancelError> {
    let handles = context
        .extension::<LaneHandles>()
        .ok_or(CancelError::Failed)?;
    let stop = handles.stop.hold_end().ok_or(CancelError::ShuttingDown)?;
    let pool = context.serve_pool().ok_or(CancelError::Failed)?;
    let terminals = context
        .extension::<RunTerminals>()
        .ok_or(CancelError::Failed)?;
    let delivery = context
        .extension::<Arc<dyn CompletionDelivery>>()
        .ok_or(CancelError::Failed)?;
    let nodes = ConnectedNodes(context.extension::<crate::nodes::HubNodes>());
    let sessions = gobby_sessions::status_sink(context);
    let terminal_id = run
        .terminal_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok());
    let held = match (terminal_id, context.extension::<SpawnOccupancy>()) {
        (Some(id), Some(occupancy)) => occupancy
            .terminal_spawns_in_doubt(&[id])
            .map_err(|_| CancelError::Failed)?,
        _ => Vec::new(),
    };
    let capture = pool.effective_capture().apart();
    // The stop hold stays in the job until reconciliation and subscriber handoff finish.
    let answer = tokio::spawn(capture.scope(async move {
        let _stop = stop;
        let terminal = terminals.terminal(run.id, terminal_id.unwrap_or_default());
        let definitions = MailboxFacts(Arc::clone(&pool));
        let execution = Execution {
            pool: &pool,
            definitions: &definitions,
            terminal: &terminal,
            delivery: delivery.as_ref().as_ref(),
            sessions: &sessions,
            machine_id: handles.hub,
            held_terminals: &held,
        };
        let reach = Reach {
            nodes: &nodes,
            user,
        };
        let processes = Processes {
            table: &SystemProcesses,
            grace: TERM_GRACE,
        };
        cancel_over_http(execution, reach, processes, &run).await
    }))
    .await
    .map_err(|_| CancelError::Failed)?
    .map_err(|_| CancelError::Failed)?;
    Ok(Cancelled {
        confirmed: answer.confirmed,
        result: answer.result,
    })
}
