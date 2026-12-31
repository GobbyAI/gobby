use std::sync::Arc;

use gobby_agents::runs::{RunReadError, RunStatus};
use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolContext, ToolDefinition};
use gobby_core::postgres_pool::Pool;
use gobby_terminals::repository::Terminal;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

mod agent;
mod live_tail;
mod output;
mod scope;

use output::{Capture, OutputWait, Sample, refusal};
use scope::{Lookup, WaitCaller};

#[derive(Deserialize, JsonSchema)]
struct AgentArgs {
    run_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct OutputArgs {
    run_id: String,
    pattern: String,
    #[serde(default = "timeout_default")]
    timeout_seconds: Value,
    #[serde(default = "interval_default")]
    poll_interval_seconds: Value,
}

fn timeout_default() -> Value {
    json!(300.0)
}

fn interval_default() -> Value {
    json!(2.0)
}

#[derive(Clone, Default)]
pub(super) struct TerminalRuntime {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    runtime: Option<Arc<crate::run_terminal::RunTerminals>>,
}

impl TerminalRuntime {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn native(&self) -> Option<Arc<crate::run_terminal::RunTerminals>> {
        self.runtime.clone()
    }

    pub(super) fn new(pool: &Arc<Pool>, services: &Extensions) -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use crate::mcp::registry_hook::TemplatesHome;
            use crate::run_terminal::{GtermRunHost, RunTerminals};

            let runtime = services.get::<RunTerminals>().or_else(|| {
                let home = services.get::<TemplatesHome>()?;
                let machine = gobby_core::machine::read_machine_id_from_home(&home.0)
                    .ok()?
                    .parse()
                    .ok()?;
                let host = GtermRunHost::new(Arc::clone(pool), home.0.clone(), machine);
                Some(RunTerminals::new(
                    Arc::clone(pool),
                    Arc::new(host),
                    Arc::new(gobby_core::process_identity::group::System),
                ))
            });
            Self { runtime }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (pool, services);
            Self::default()
        }
    }

    pub(super) fn available(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return self.runtime.is_some();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        false
    }

    async fn capture(&self, run: Uuid, terminal: &Terminal) -> Capture {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(runtime) = &self.runtime {
            use gobby_agents::capture::Held;

            return match runtime
                .terminal(run, terminal.id)
                .capture_tail(terminal, output::CAPTURE_LINES)
                .await
            {
                Ok(Held::Attempt(Some(output))) => Capture::Text(output.text),
                Ok(Held::Attempt(None) | Held::OtherAttempt) => Capture::Gone,
                Err(_) => Capture::Failed,
            };
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = (run, terminal);
        Capture::Failed
    }
}

pub(super) fn agent_tool(pool: Arc<Pool>) -> ToolDefinition {
    ToolDefinition::new(
        "wait_for_agent",
        "Create a one-shot durable subscription to an agent run, then end the turn. The daemon wakes this session with the result when the run completes. Repeated calls are idempotent recovery behavior. Active terminal-backed runs advertise the separate bounded get_agent_live_output path.",
        move |context, args: AgentArgs| {
            let pool = Arc::clone(&pool);
            async move { Ok(agent::wait(&pool, &context, &args.run_id).await) }
        },
    )
}

pub(super) fn output_tool(pool: Arc<Pool>, runtime: TerminalRuntime) -> ToolDefinition {
    ToolDefinition::new(
        "wait_for_output",
        "Block until an agent's terminal output matches a bounded regular expression.",
        move |context, args: OutputArgs| {
            let pool = Arc::clone(&pool);
            let runtime = runtime.clone();
            async move { Ok(wait_for_output(&pool, &runtime, &context, args).await) }
        },
    )
    .read_only(true)
}

async fn wait_for_output(
    pool: &Pool,
    runtime: &TerminalRuntime,
    context: &ToolContext,
    args: OutputArgs,
) -> Value {
    let Some(caller) = WaitCaller::verified(context) else {
        return refusal(
            "missing_session_context",
            "wait_for_output requires an active MCP session",
        );
    };
    let initial = pool
        .read_snapshot(async |tx| -> Result<_, RunReadError> {
            let id = match caller.lookup(tx, &args.run_id).await? {
                Lookup::Found(id) => id,
                Lookup::Missing => return Ok(Err(invalid_run(&args.run_id))),
                Lookup::Ambiguous(_) => {
                    let reference = args.run_id.trim().to_ascii_lowercase();
                    return Ok(Err(refusal(
                        "invalid_run",
                        format!("Ambiguous agent run ID prefix: {reference}"),
                    )));
                }
            };
            Ok(caller
                .run(tx, id, false)
                .await?
                .ok_or_else(|| invalid_run(&args.run_id)))
        })
        .await;
    let run = match initial {
        Ok(Ok(run)) => run,
        Ok(Err(response)) => return response,
        Err(_) => {
            return refusal(
                "runtime_unavailable",
                "terminal runtime registry is unavailable",
            );
        }
    };
    if run.terminal_id.is_none() {
        return refusal(
            "no_terminal",
            format!("Agent run {} has no terminal", run.id),
        );
    }
    let wait = match OutputWait::new(
        &args.pattern,
        &args.timeout_seconds,
        &args.poll_interval_seconds,
    ) {
        Ok(wait) => wait,
        Err(response) => return response,
    };
    if !runtime.available() {
        return refusal(
            "runtime_unavailable",
            "terminal runtime registry is unavailable",
        );
    }
    wait.poll(run.status, || sample(pool, runtime, &caller, run.id))
        .await
}

async fn sample(
    pool: &Pool,
    runtime: &TerminalRuntime,
    caller: &WaitCaller,
    id: Uuid,
) -> Result<Sample, Value> {
    let (status, terminal) = admitted(pool, caller, id).await?;
    let Some(terminal) = terminal else {
        return Ok(Sample {
            status,
            capture: Capture::Gone,
        });
    };
    let mut capture = runtime.capture(id, &terminal).await;
    // The capture takes time: its text goes only to a caller who may still read this pane.
    let (_, current) = admitted(pool, caller, id).await?;
    if current.is_none_or(|current| current.id != terminal.id) {
        capture = Capture::Gone;
    }
    Ok(Sample { status, capture })
}

/// The run's status and its pane, as far as the caller may read them now.
async fn admitted(
    pool: &Pool,
    caller: &WaitCaller,
    id: Uuid,
) -> Result<(RunStatus, Option<Terminal>), Value> {
    let read = pool
        .read_snapshot(async |tx| -> Result<_, RunReadError> {
            let Some(run) = caller.run(tx, id, false).await? else {
                return Ok(None);
            };
            let terminal = if let Some(id) = run
                .terminal_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
            {
                gobby_terminals::repository::get(tx, id)
                    .await?
                    .filter(|pane| {
                        pane.machine_id == run.machine_id
                            && pane.project_id == caller.project_id
                            && (pane.agent_run_id == Some(run.id)
                                || (pane.agent_run_id.is_none()
                                    && run.child_session_id.is_some()
                                    && pane.session_id == run.child_session_id))
                    })
            } else {
                None
            };
            Ok(Some((run.status, terminal)))
        })
        .await;
    match read {
        Ok(Some(admitted)) => Ok(admitted),
        Ok(None) => Err(invalid_run(&id.to_string())),
        Err(_) => Err(refusal("capture_failed", "terminal capture is unavailable")),
    }
}

fn missing(reference: &str) -> Value {
    json!({"success": false, "error": format!("Agent run {reference} not found")})
}

fn ambiguous(reference: &str, candidates: &[Uuid]) -> Value {
    let normalized = reference.trim().to_ascii_lowercase();
    json!({
        "success": false,
        "status": "error",
        "error": format!("Ambiguous agent run ID prefix: {normalized}"),
        "error_code": "INVALID_ARGUMENTS",
        "run_id": reference,
        "matches": candidates,
    })
}

fn invalid_run(reference: &str) -> Value {
    refusal("invalid_run", format!("Agent run {reference} not found"))
}

fn terminal(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Success | RunStatus::Error | RunStatus::Timeout | RunStatus::Cancelled
    )
}
