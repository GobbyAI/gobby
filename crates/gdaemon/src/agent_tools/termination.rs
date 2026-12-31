//! Dispatch for stop, kill and parent-scoped helper cancellation.

use std::sync::Arc;

use gobby_agents::node_cancel::{CallerUser, Reach};
use gobby_agents::run_process::{Processes, TERM_GRACE};
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_agents::runs::{AgentRunRow, RunStatus};
use gobby_agents::self_end::OwnStops;
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_agents::step_instances::delete_step_instances;
use gobby_agents::termination_execution::{Execution, KillMode, stop_run};
use gobby_agents::termination_requests::AdmittedKill;
use gobby_agents::unhealthy::{SweepPass, process::SystemProcesses};
use gobby_core::family::Extensions;
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolDefinition};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::{mutate::StatusSink, variables::StepInstanceMutation};
use serde_json::{Value, json};
use uuid::Uuid;

use super::MailboxFacts;
use super::termination_admission::{self as admission, HelperArgs, KillArgs, StopArgs};
use crate::front_door::hook_execution::lanes::LaneHandles;
use crate::nodes::HubNodes;
use crate::nodes::run_cancel::ConnectedNodes;
use crate::periodic::unhealthy_agents::{held_terminals, sweep_owners};
use crate::run_cleanup::RunCleanup;
use crate::run_terminal::RunTerminals;

#[derive(Clone)]
pub(super) struct Runtime {
    pub(super) definitions: Arc<MailboxFacts>,
    pub(super) ports: Option<Arc<Ports>>,
}

pub(super) struct Ports {
    pub(super) handles: Arc<LaneHandles>,
    pub(super) terminals: Arc<RunTerminals>,
    pub(super) delivery: Arc<dyn CompletionDelivery>,
    pub(super) sessions: StatusSink,
    pub(super) cleanup: Arc<RunCleanup>,
    nodes: ConnectedNodes,
    pub(super) occupancy: Option<Arc<SpawnOccupancy>>,
}

impl Runtime {
    pub(super) fn new(
        pool: Arc<Pool>,
        services: &Extensions,
        terminals: Option<Arc<RunTerminals>>,
    ) -> Self {
        Self {
            definitions: Arc::new(MailboxFacts(pool)),
            ports: terminals.and_then(|terminals| Ports::bind(services, terminals).map(Arc::new)),
        }
    }
}

impl Ports {
    pub(super) fn own_stops(&self, caller: Option<&ToolCaller>) -> OwnStops {
        OwnStops {
            nodes: Arc::new(ConnectedNodes(self.nodes.0.clone())),
            user: caller_user(caller),
            processes: Arc::new(SystemProcesses),
            grace: TERM_GRACE,
        }
    }

    fn bind(services: &Extensions, terminals: Arc<RunTerminals>) -> Option<Self> {
        let handles = services.get::<LaneHandles>()?;
        let sessions = gobby_sessions::status_sink_from(
            Arc::clone(&handles.publisher),
            Some(Arc::clone(&handles.status)),
            Some(Arc::clone(&handles.activity)),
        );
        Some(Self {
            handles,
            terminals,
            delivery: Arc::clone(services.get::<Arc<dyn CompletionDelivery>>()?.as_ref()),
            sessions,
            cleanup: services.get()?,
            nodes: ConnectedNodes(services.get::<HubNodes>()),
            occupancy: services.get(),
        })
    }
}

pub(super) fn tools(runtime: Runtime) -> [ToolDefinition; 3] {
    let stop_runtime = runtime.clone();
    let kill_runtime = runtime.clone();
    [
        ToolDefinition::new(
            "stop_agent",
            "Stop a running agent and mark its run cancelled.",
            move |context, args: StopArgs| {
                let runtime = stop_runtime.clone();
                async move { Ok(stop(&runtime, &context, &args.run_id).await) }
            },
        ),
        ToolDefinition::new(
            "kill_agent",
            "Kill a running agent process and close its terminal.",
            move |context, args: KillArgs| {
                let runtime = kill_runtime.clone();
                async move { Ok(kill(&runtime, &context, args).await) }
            },
        ),
        ToolDefinition::new(
            "cancel_stale_helpers",
            "Cancel active runs of the named helper spawned by a parent session.",
            move |context, args: HelperArgs| {
                let runtime = runtime.clone();
                async move { Ok(helpers(&runtime, &context, args).await) }
            },
        ),
    ]
}

async fn stop(runtime: &Runtime, context: &ToolContext, run_id: &str) -> Value {
    let definitions = &runtime.definitions;
    let run = match admission::stop(&definitions.0, definitions, context, run_id).await {
        Ok(run) => run,
        Err(answer) => return answer,
    };
    let mut answer = execute(runtime, context, Action::Stop(run)).await;
    if answer["success"] == json!(true) {
        answer["run_id"] = json!(run_id);
        answer["message"] = json!(format!("Agent run {run_id} stopped"));
    }
    answer
}

async fn kill(runtime: &Runtime, context: &ToolContext, args: KillArgs) -> Value {
    let definitions = &runtime.definitions;
    let kill = match admission::kill(&definitions.0, definitions, context, &args).await {
        Ok(kill) => kill,
        Err(answer) => return answer,
    };
    let mode = KillMode {
        debug: args.debug,
        stop: args.stop,
    };
    execute(runtime, context, Action::Kill(kill, mode)).await
}

async fn helpers(runtime: &Runtime, context: &ToolContext, args: HelperArgs) -> Value {
    let definitions = &runtime.definitions;
    let runs = match admission::helpers(&definitions.0, definitions, context, &args).await {
        Ok(runs) => runs,
        Err(answer) => return answer,
    };
    let mut cancelled = Vec::new();
    let mut errors = Vec::new();
    for run in runs {
        let result = stop(runtime, context, &run.to_string()).await;
        if result["success"] == json!(true) {
            cancelled.push(run);
        } else {
            let error = result["error"].as_str().unwrap_or("unknown");
            errors.push(json!({"run_id": run, "error": error}));
        }
    }
    json!({"success": true, "cancelled": cancelled, "errors": errors, "count": cancelled.len()})
}

enum Action {
    Stop(AgentRunRow),
    Kill(AdmittedKill, KillMode),
}

async fn execute(runtime: &Runtime, context: &ToolContext, action: Action) -> Value {
    let Some(ports) = runtime.ports.clone() else {
        return json!({"success": false, "error": "Agent termination services are unavailable"});
    };
    let Some(hold) = ports.handles.stop.hold_end() else {
        let mut answer = json!({"success": false, "error": "Daemon shutdown is in progress"});
        if matches!(action, Action::Kill(..)) {
            answer["error_code"] = json!("daemon_shutdown");
        }
        return answer;
    };
    let definitions = Arc::clone(&runtime.definitions);
    let capture = definitions.0.effective_capture().apart();
    let caller = admission::caller(context);
    let user = caller_user(context.caller.as_ref());
    tokio::spawn(capture.scope(async move {
        let _hold = hold;
        perform(&ports, &definitions, caller, user, action).await
    }))
    .await
    .unwrap_or_else(|_| failed())
}

async fn perform(
    ports: &Ports,
    definitions: &MailboxFacts,
    caller: Option<Uuid>,
    user: CallerUser,
    action: Action,
) -> Value {
    let run = match &action {
        Action::Stop(run) => run,
        Action::Kill(kill, _) => &kill.run,
    };
    let terminal_id = run
        .terminal_id
        .as_deref()
        .and_then(|id| id.parse::<Uuid>().ok());
    let owners = sweep_owners(
        Some(ports.handles.worker_ops.as_ref().clone()),
        ports.occupancy.clone(),
    );
    let held = held_terminals(owners.as_ref(), terminal_id.as_slice()).await;
    let terminal = ports
        .terminals
        .terminal(run.id, terminal_id.unwrap_or_default());
    let execution = Execution {
        pool: &definitions.0,
        definitions,
        terminal: &terminal,
        delivery: ports.delivery.as_ref(),
        sessions: &ports.sessions,
        machine_id: ports.handles.hub,
        held_terminals: &held,
    };
    let reach = Some(Reach {
        nodes: &ports.nodes,
        user,
    });
    let processes = Processes {
        table: &SystemProcesses,
        grace: TERM_GRACE,
    };
    let stopped = match &action {
        Action::Stop(run) => stop_run(execution, reach, processes, caller, run).await,
        Action::Kill(kill, mode) => {
            ports
                .cleanup
                .kill(execution, reach, processes, caller, kill, *mode)
                .await
        }
    };
    let stopped = match stopped {
        Ok(Ok(stopped)) => stopped,
        Ok(Err(refusal)) => return refusal.answer(run.id),
        Err(_) => return failed(),
    };
    let mut process = stopped.process.map_or_else(
        || json!({"success": true, "terminal_killed": terminal_id.is_some()}),
        |process| process.answer(),
    );
    let mode = match action {
        Action::Stop(_) => KillMode {
            debug: false,
            stop: true,
        },
        Action::Kill(_, mode) => mode,
    };
    if !mode.stop {
        process["workflow_stopped"] = json!(false);
        return process;
    }
    let count = if stopped.ended.ended_here && !mode.debug {
        let count = clear_steps(&definitions.0, run).await;
        ports
            .cleanup
            .clean(&SweepPass {
                ended: vec![run.id],
                ..SweepPass::default()
            })
            .await;
        count
    } else {
        None
    };
    if matches!(action, Action::Stop(_)) {
        return json!({
            "success": true,
            "status": "cancelled",
            "terminal_reason": "user_cancelled",
            "agent_step_instances_deleted": count,
        });
    }
    process["status"] = json!(if stopped.ended.status == RunStatus::Error {
        "error"
    } else {
        "cancelled"
    });
    if stopped.ended.status != RunStatus::Error {
        process["terminal_reason"] = json!("user_cancelled");
    }
    process["workflow_stopped"] = json!(true);
    if let Some(count) = count {
        process["agent_step_instances_deleted"] = json!(count);
    }
    process
}

async fn clear_steps(pool: &Pool, run: &AgentRunRow) -> Option<u64> {
    let session = run.child_session_id?;
    pool.fenced_transaction(None, async |txn| {
        txn.acquire_lock(&StepInstanceMutation::new(session))
            .await?;
        if txn
            .query_opt(
                "SELECT c.id FROM sessions c JOIN agent_runs r ON r.child_session_id = c.id
             WHERE c.id = $1 AND c.agent_run_id = r.id AND r.id = $2
               AND c.machine_id = r.machine_id AND r.status IN ('cancelled', 'error')
             FOR UPDATE OF c",
                &[&session, &run.id],
            )
            .await?
            .is_none()
        {
            return Ok::<_, TransactionError>(None);
        }
        delete_step_instances(txn, session).await.map(Some)
    })
    .await
    .ok()
    .flatten()
}

fn caller_user(caller: Option<&ToolCaller>) -> CallerUser {
    let user = match caller {
        Some(ToolCaller::ApiKey { user_id } | ToolCaller::Browser { user_id }) => Some(user_id),
        Some(ToolCaller::Session { user_id, .. } | ToolCaller::Agent { user_id, .. })
        | Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::Bound { user_id, .. },
        }) => user_id.as_ref(),
        Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::Unbound { .. },
        })
        | None => {
            return CallerUser::Unbound;
        }
    };
    CallerUser::Bound(user.and_then(|id| id.parse().ok()))
}

fn failed() -> Value {
    json!({"success": false, "error": "Agent run could not be terminated"})
}
