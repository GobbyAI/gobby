//! The self-scoped MCP entry point for ending a run.

mod facts;

use std::sync::Arc;

use gobby_agents::effects::EffectFailure;
use gobby_agents::self_end::{Caller, SelfEnd, SelfEndJobs, end_agent_run, read_end_run};
use gobby_agents::structured_end::ClaimRelease;
use gobby_agents::unhealthy::SweepPass;
use gobby_core::mcp::{ToolContext, ToolDefinition};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::agent_end_stage::build_agent_end_payload;
use gobby_tasks::write::{
    WriteError,
    run_claim_release::{ClaimKind, RunClaim, lock_run_claim_in, release_run_claim_in},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::termination::Runtime;
use crate::periodic::unhealthy_agents::{held_terminals, sweep_owners};

pub(super) fn tool(runtime: Runtime) -> ToolDefinition {
    let jobs = Arc::new(SelfEndJobs::default());
    let array = json!({"type": ["array", "null"], "items": {"type": "string"}});
    ToolDefinition::from_input_schema(
        "end_agent_run",
        "Store a structured handoff and end the calling agent run.",
        json!({
            "type": "object",
            "properties": {
                "current_state": {"type": "string"},
                "next_steps": {"type": "array", "items": {"type": "string"}},
                "what_was_accomplished": array,
                "key_decisions": array,
                "problems_encountered": array,
                "what_didnt_work": array,
                "blockers": array,
                "notes": array,
                "references": array,
            },
            "required": ["current_state", "next_steps"],
        }),
        move |context, arguments| {
            let runtime = runtime.clone();
            let jobs = Arc::clone(&jobs);
            async move { Ok(end(runtime, jobs, &context, arguments).await) }
        },
    )
}

async fn end(
    runtime: Runtime,
    jobs: Arc<SelfEndJobs>,
    context: &ToolContext,
    arguments: Value,
) -> Value {
    let Some(arguments) = arguments.as_object() else {
        return invalid_handoff("Handoff arguments must be an object");
    };
    if let Err(error) = build_agent_end_payload(arguments) {
        return invalid_handoff(&error);
    }
    let caller = Caller {
        run_id: context
            .agent_run_id
            .as_deref()
            .and_then(|id| id.parse().ok()),
        session_id: super::termination_admission::caller(context),
    };
    if caller.run_id.is_none() && caller.session_id.is_none() {
        return json!({"success": false, "error": "No active session context available"});
    }
    let pool = Arc::clone(&runtime.definitions.0);
    let run = match read_end_run(&pool, caller).await {
        Ok(Ok(run)) => run,
        Ok(Err(answer)) => return answer,
        Err(_) => return json!({"success": false, "error": "agent run lookup failed"}),
    };
    let Some(ports) = runtime.ports else {
        return unavailable();
    };
    let Some(hold) = ports.handles.stop.hold_end() else {
        return json!({
            "success": false, "run_id": run.id,
            "error": "Agent ending is shutting down", "error_code": "self_end_shutting_down",
        });
    };
    let arguments = arguments.clone();
    let stops = ports.own_stops(context.caller.as_ref());
    let capture = pool.effective_capture().apart();
    tokio::spawn(capture.scope(async move {
        let _hold = hold;
        let terminal_id = run
            .terminal_id
            .as_deref()
            .and_then(|id| id.parse::<Uuid>().ok());
        let owners = sweep_owners(
            Some(ports.handles.worker_ops.as_ref().clone()),
            ports.occupancy.clone(),
        );
        let held = held_terminals(owners.as_ref(), terminal_id.as_slice()).await;
        let facts = facts::collect(&pool, &ports.handles, &run).await;
        let execution = SelfEnd {
            pool: Arc::clone(&pool),
            terminal: Arc::new(
                ports
                    .terminals
                    .terminal(run.id, terminal_id.unwrap_or_default()),
            ),
            delivery: Arc::clone(&ports.delivery),
            claims: Arc::new(ReleaseClaim {
                pool,
                run_id: run.id,
                claimer: run.claimed_session_id,
            }),
            sessions: Arc::clone(&ports.sessions),
            machine_id: ports.handles.hub,
            held_terminals: held,
            stops,
        };
        // Pin fact collection and ending to the same run if the session has been rebound.
        let caller = Caller {
            run_id: Some(run.id),
            ..caller
        };
        let answer = end_agent_run(&jobs, execution, caller, &arguments, &facts.as_ref()).await;
        if answer["success"] == json!(true) {
            ports
                .cleanup
                .clean(&SweepPass {
                    ended: vec![run.id],
                    ..SweepPass::default()
                })
                .await;
        }
        answer
    }))
    .await
    .unwrap_or_else(|_| unavailable())
}

struct ReleaseClaim {
    pool: Arc<Pool>,
    run_id: Uuid,
    claimer: Option<Uuid>,
}

impl ClaimRelease for ReleaseClaim {
    fn release_claim(&self, task_id: Uuid, owner: Uuid) -> BoxFut<'_, Result<(), EffectFailure>> {
        Box::pin(async move {
            let claim = RunClaim {
                run_id: self.run_id,
                task_id,
                session_id: owner,
                claimer: self.claimer,
                kind: ClaimKind::Owned {
                    owner_may_resume: false,
                },
            };
            self.pool
                .fenced_transaction(None, async |tx| {
                    if lock_run_claim_in(tx, &claim).await?.is_none() {
                        release_run_claim_in(tx, &claim, chrono::Utc::now()).await?;
                    }
                    Ok::<_, WriteError>(())
                })
                .await
                .map_err(|_| EffectFailure {
                    code: "task_claim_release_failed".into(),
                    stage: None,
                })
        })
    }
}

fn invalid_handoff(error: &str) -> Value {
    json!({"success": false, "error": error, "error_code": "invalid_handoff"})
}

fn unavailable() -> Value {
    json!({"success": false, "error": "Agent termination services are unavailable"})
}
