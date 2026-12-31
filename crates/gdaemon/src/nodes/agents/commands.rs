//! Node command dispatch: spawn, cancel and terminal write, answered over the node channel.
//!
//! Admission runs in arrival order and commits each command's state effects. Every reply that
//! names a run then waits for that run's earlier turns. A spawn starts its preparation only once
//! its acceptance is delivered; an undelivered acceptance cancels the run.
#[cfg(unix)]
mod model_lookup;
#[cfg(unix)]
mod spawn_check;
#[cfg(unix)]
mod stale_remove;
#[cfg(unix)]
mod stop_exact;

use super::{NodeAgents, launch::LaunchContext};
#[cfg(unix)]
use super::{
    Preparing, code_index,
    lanes::Turn,
    launch::{LaunchFailure, cancelled_failure, now_ms, record_failure, spawn_plan, start_planned},
    repair::RepairEnv,
    state::{RunPhase, RunRecord},
    workspace::{self, plan_workspace},
};
use crate::node_commands::workspace_bind::WorkspaceBindCommand;
use crate::node_commands::{
    CONTRACT_VERSION, CancelCommand, CancelPayload, SpawnCommand, SpawnPayload, Stage,
    StopExactCommand, WriteCommand, WritePayload,
};
#[cfg(unix)]
use crate::node_commands::{CancelSignal, ExitReason, StopExactPayload, WriteKind};
#[cfg(unix)]
use crate::pane_detection::{PROMPT_PANE_BYTES, PROMPT_PANE_LINES, pane_fingerprint};
#[cfg(unix)]
use gobby_ai::llm::endpoint_prepare::ModelLookup;
#[cfg(unix)]
use gobby_terminals::control::{
    ControlError, KillSignal, WriteKind as TerminalWriteKind, WriteRequest,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use std::{path::PathBuf, sync::PoisonError};
#[cfg(unix)]
use tokio::sync::{Mutex, OwnedMutexGuard, watch};

/// Accepted or live runs one node holds before it refuses a spawn.
#[cfg(unix)]
const LIVE_LIMIT: usize = 1_000;
/// Preparation past this bound fails the run as `prepare_timeout`.
pub(crate) const PREPARE_TIMEOUT: Duration = Duration::from_secs(300);
/// TERM grace before the host escalates a cancel to SIGKILL. It stays inside the host call deadline.
#[cfg(unix)]
const CANCEL_GRACE_MS: u64 = 1_000;
/// Seed bound for the `uv` environment seed.
#[cfg(unix)]
pub(crate) const SEED_TIMEOUT: Duration = Duration::from_secs(180);

/// One admitted command. A reply decided at admission still waits for its run's earlier turns
/// when it names a run; a cancel or write waits for them before it acts.
pub enum Admitted {
    Answered(Dispatched),
    #[cfg(unix)]
    StaleRemoval(Arc<NodeAgents>, crate::node_commands::RemoveCommand),
    /// A checked spawn whose model is asked for before the run is accepted.
    #[cfg(unix)]
    Lookup {
        agents: Arc<NodeAgents>,
        context: Arc<LaunchContext>,
        request_id: String,
        payload: Box<SpawnPayload>,
        lookup: ModelLookup,
    },
    #[cfg(unix)]
    Cancel {
        agents: Arc<NodeAgents>,
        request_id: String,
        run_id: String,
        signal: KillSignal,
        turn: Turn,
    },
    #[cfg(unix)]
    StopExact {
        agents: Arc<NodeAgents>,
        request_id: String,
        payload: StopExactPayload,
        superseded: bool,
        turn: Turn,
    },
    #[cfg(unix)]
    Write {
        agents: Arc<NodeAgents>,
        request_id: String,
        run_id: String,
        payload: WritePayload,
        turn: Turn,
    },
}

impl Admitted {
    /// Waits for this command's turn, then runs it.
    pub async fn run(self) -> Dispatched {
        match self {
            Self::Answered(dispatched) => dispatched.in_turn().await,
            #[cfg(unix)]
            Self::StaleRemoval(agents, command) => stale_remove::run(&agents, command).await,
            #[cfg(unix)]
            Self::Lookup {
                agents,
                context,
                request_id,
                payload,
                lookup,
            } => match model_lookup::find(&lookup).await {
                Ok(model) => {
                    let accepted = accept(&agents, &context, &request_id, *payload, Some(model));
                    accepted.await.in_turn().await
                }
                Err(message) => Dispatched::answer(reply_err(
                    &request_id,
                    "model_unavailable",
                    message,
                    Stage::None,
                )),
            },
            #[cfg(unix)]
            Self::Cancel {
                agents,
                request_id,
                run_id,
                signal,
                turn,
            } => {
                turn.wait().await;
                let reply = cancel_turn(&agents, &request_id, &run_id, signal).await;
                Dispatched::held(reply, turn)
            }
            #[cfg(unix)]
            Self::StopExact {
                agents,
                request_id,
                payload,
                superseded,
                turn,
            } => {
                turn.wait().await;
                let result = stop_exact::run(&agents, payload, superseded).await;
                Dispatched::held(reply_ok(&request_id, json!(result)), turn)
            }
            #[cfg(unix)]
            Self::Write {
                agents,
                request_id,
                run_id,
                payload,
                turn,
            } => {
                turn.wait().await;
                let reply = write_turn(&agents, &request_id, &run_id, &payload).await;
                Dispatched::held(reply, turn)
            }
        }
    }
}

/// A command's reply. It holds the run's turn until the reply is delivered or dropped, so a
/// later command on the run waits for the reply to leave. A spawn's preparation starts only
/// when [`Dispatched::delivered`] reports the acceptance sent.
pub struct Dispatched {
    pub reply: Value,
    #[cfg(unix)]
    turn: Option<Turn>,
    #[cfg(unix)]
    release: Release,
}

impl Dispatched {
    fn answer(reply: Value) -> Self {
        Self {
            reply,
            #[cfg(unix)]
            turn: None,
            #[cfg(unix)]
            release: Release::default(),
        }
    }

    /// The reply once its run's earlier turns have ended.
    async fn in_turn(self) -> Self {
        #[cfg(unix)]
        if let Some(turn) = &self.turn {
            turn.wait().await;
        }
        self
    }

    #[cfg(unix)]
    fn held(reply: Value, turn: Turn) -> Self {
        Self {
            reply,
            turn: Some(turn),
            release: Release::default(),
        }
    }

    /// Records the reply as delivered: starts any preparation, then ends the turn. Dropping
    /// the reply without this call cancels a run it accepted.
    pub fn delivered(self) {
        #[cfg(unix)]
        {
            let Self { turn, release, .. } = self;
            release.start();
            drop(turn);
        }
    }

    /// Takes the reply for a caller that sends nothing, which counts as delivered.
    pub fn into_reply(self) -> Value {
        let reply = self.reply;
        #[cfg(unix)]
        {
            self.release.start();
            drop(self.turn);
        }
        reply
    }
}

/// A spawned run's preparation, held until its acceptance is delivered. Dropped before then, it
/// cancels the run.
#[derive(Default)]
#[cfg(unix)]
pub struct Release(Option<Box<Prepare>>);

#[cfg(unix)]
impl Release {
    fn start(mut self) {
        if let Some(prepare) = self.0.take() {
            tokio::spawn(prepare.run());
        }
    }
}

#[cfg(unix)]
impl Drop for Release {
    fn drop(&mut self) {
        if let Some(prepare) = self.0.take() {
            tokio::spawn(prepare.abandon());
        }
    }
}

/// A spawned run's preparation. It holds the run's `busy` lock until the run settles.
#[cfg(unix)]
struct Prepare {
    agents: Arc<NodeAgents>,
    context: Arc<LaunchContext>,
    payload: SpawnPayload,
    cancelled: watch::Receiver<bool>,
    busy: OwnedMutexGuard<()>,
}

#[cfg(unix)]
impl Prepare {
    /// Prepares and launches the run, settles it on failure, and clears its preparation entry.
    async fn run(self) {
        let Self {
            agents,
            context,
            payload,
            cancelled,
            busy,
        } = self;
        let run_id = payload.run_id.clone();
        if let Err(failure) = prelaunch(&agents, &context, &payload, cancelled).await {
            record_failure(&agents, &run_id, failure).await;
        }
        finish(&agents, &run_id, busy);
    }

    /// Cancels a run whose acceptance never reached the hub: commits its cancel record, so a
    /// retried spawn answers `cancelled`, and settles it unlaunched without preparing anything.
    async fn abandon(self) {
        let Self {
            agents,
            payload,
            busy,
            ..
        } = self;
        let run_id = payload.run_id;
        {
            let mut state = agents.state.lock().await;
            let mut next = state.clone();
            next.cancelled.entry(run_id.clone()).or_insert_with(now_ms);
            match next.commit(&agents.home, &agents.changed) {
                Ok(()) => *state = next,
                Err(error) => {
                    tracing::warn!(
                        target: "gobby.nodes.agents",
                        "gdaemon node: record cancel of undelivered run {run_id}: {error:#}"
                    );
                }
            }
        }
        record_failure(&agents, &run_id, cancelled_failure()).await;
        finish(&agents, &run_id, busy);
    }
}

/// Clears a settled run's preparation entry, then releases its `busy` lock.
#[cfg(unix)]
fn finish(agents: &NodeAgents, run_id: &str, busy: OwnedMutexGuard<()>) {
    agents
        .preparing
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(run_id);
    // Last, so a cancel that waits on the lock reads the settled phase.
    drop(busy);
}

/// Admits one command frame in arrival order.
pub async fn admit(
    agents: &Arc<NodeAgents>,
    context: &Arc<LaunchContext>,
    frame: Value,
) -> Admitted {
    let request_id = frame["request_id"].as_str().unwrap_or_default().to_owned();
    if frame["v"].as_u64() != Some(CONTRACT_VERSION) {
        return answered(reply_err(
            &request_id,
            "unsupported_version",
            "unsupported command contract version",
            Stage::None,
        ));
    }
    let command = frame["command"].as_str().unwrap_or_default().to_owned();
    match command.as_str() {
        "agent.spawn" => match serde_json::from_value::<SpawnCommand>(frame) {
            Ok(command) => spawn(agents, context, &request_id, command.payload).await,
            Err(error) => answered(invalid_payload(&request_id, &error)),
        },
        "agent.cancel" => match serde_json::from_value::<CancelCommand>(frame) {
            Ok(command) => cancel(agents, request_id, command.payload).await,
            Err(error) => answered(invalid_payload(&request_id, &error)),
        },
        "agent.stop_exact" => match serde_json::from_value::<StopExactCommand>(frame) {
            #[cfg(unix)]
            Ok(command) => stop_exact::admit(agents, request_id, command.payload).await,
            #[cfg(not(unix))]
            Ok(_) => answered(unsupported_platform(&request_id)),
            Err(error) => answered(invalid_payload(&request_id, &error)),
        },
        "terminal.write" => match serde_json::from_value::<WriteCommand>(frame) {
            Ok(command) => write(agents, request_id, command.payload).await,
            Err(error) => answered(invalid_payload(&request_id, &error)),
        },
        #[cfg(unix)]
        "workspace.remove" => {
            match serde_json::from_value::<crate::node_commands::RemoveCommand>(frame) {
                Ok(command) => Admitted::StaleRemoval(Arc::clone(agents), command),
                Err(error) => answered(invalid_payload(&request_id, &error)),
            }
        }
        "workspace.bind" => match serde_json::from_value::<WorkspaceBindCommand>(frame) {
            Ok(command) => {
                match super::workspace_bind::bind(context.home.clone(), command.payload).await {
                    Ok(result) => answered(reply_ok(&request_id, json!(result))),
                    Err(refusal) => {
                        let (code, message, stage) = super::workspace_bind::refusal_reply(refusal);
                        answered(reply_err(&request_id, code, message, stage))
                    }
                }
            }
            Err(_) => answered(reply_err(
                &request_id,
                "invalid_payload",
                "invalid workspace binding payload",
                Stage::None,
            )),
        },
        #[cfg(unix)]
        "checkout.read" => answered(
            crate::nodes::checkout_read::dispatch(agents, &context.home, frame)
                .await
                .unwrap_or_else(|code| {
                    reply_err(&request_id, code, "checkout read refused", Stage::None)
                }),
        ),
        _ => answered(reply_err(
            &request_id,
            "unknown_command",
            "unknown command",
            Stage::None,
        )),
    }
}

/// Answers one command frame in full: admission, the run's turn, then the reply.
pub async fn dispatch(agents: Arc<NodeAgents>, context: Arc<LaunchContext>, frame: Value) -> Value {
    admit(&agents, &context, frame)
        .await
        .run()
        .await
        .into_reply()
}

fn answered(reply: Value) -> Admitted {
    Admitted::Answered(Dispatched::answer(reply))
}

/// Admits a spawn. One that has to name its model asks the model server in its own turn.
#[cfg(unix)]
async fn spawn(
    agents: &Arc<NodeAgents>,
    context: &Arc<LaunchContext>,
    request_id: &str,
    mut payload: SpawnPayload,
) -> Admitted {
    if let Err((code, message)) = spawn_check::check(agents, context, &payload) {
        return answered(reply_err(request_id, code, message, Stage::None));
    }
    let lookup = payload.model_lookup.take();
    // `accept` refuses such a variable, after its answers to a cancelled or repeated run.
    let refused = spawn_check::refused_variable(&payload).is_some();
    let Some(lookup) = lookup.filter(|_| !refused) else {
        return Admitted::Answered(accept(agents, context, request_id, payload, None).await);
    };
    Admitted::Lookup {
        agents: Arc::clone(agents),
        context: Arc::clone(context),
        request_id: request_id.to_owned(),
        payload: Box::new(payload),
        lookup,
    }
}

/// Accepts a spawn and commits the acceptance. Preparation starts when the reply is delivered.
/// The run takes `found`, the model that this machine looked up.
#[cfg(unix)]
async fn accept(
    agents: &Arc<NodeAgents>,
    context: &Arc<LaunchContext>,
    request_id: &str,
    mut payload: SpawnPayload,
    found: Option<String>,
) -> Dispatched {
    let mut result = json!({"accepted": true});
    if let Some(model) = found {
        result["model"] = json!(model);
        if payload.provider == "codex" {
            let setting = format!("model={}", result["model"]);
            payload.codex_config_overrides.push(setting);
        }
        payload.model = Some(model);
    }
    let run_id = payload.run_id.clone();
    let mut state = agents.state.lock().await;
    // Taken under the state lock, so the run's turns follow the order its admissions commit.
    let turn = agents.lanes.enter(&run_id);
    if state.cancelled.contains_key(&run_id) {
        return Dispatched::held(
            reply_err(request_id, "cancelled", "run was cancelled", Stage::None),
            turn,
        );
    }
    if state.runs.contains_key(&run_id) {
        return Dispatched::held(reply_ok(request_id, json!({"accepted": true})), turn);
    }
    // A refusal here proves this fresh request has no accepted run or launch effects.
    if let Some(key) = spawn_check::refused_variable(&payload) {
        drop(state);
        let name: String = key.escape_default().take(80).collect();
        let message = format!("Node launch disallows extra_env key \"{name}\"");
        tracing::warn!(target: "gobby.nodes.agents", "{message}");
        return Dispatched::held(
            reply_err(request_id, "invalid_payload", message, Stage::None),
            turn,
        );
    }
    if state.live_and_accepted() >= LIVE_LIMIT {
        let message = format!("node holds {LIVE_LIMIT} live or accepted runs");
        return Dispatched::held(
            reply_err(request_id, "command_failed", message, Stage::None),
            turn,
        );
    }
    let mut next = state.clone();
    next.runs.insert(
        run_id.clone(),
        RunRecord {
            terminal_id: payload.terminal_id.clone(),
            phase: RunPhase::Accepted,
            accepted_at_ms: now_ms(),
            workspace: None,
            host_terminal_id: None,
            prompt_exit_pending: false,
        },
    );
    if let Err(error) = next.commit(&agents.home, &agents.changed) {
        let message = format!("record accepted run: {error:#}");
        return Dispatched::held(
            reply_err(request_id, "command_failed", message, Stage::None),
            turn,
        );
    }
    *state = next;
    let (cancel, cancelled) = watch::channel(false);
    let busy = Arc::new(Mutex::new(()));
    // Taken before the run is visible to cancel, so a cancel waits for this preparation to end.
    let guard = Arc::clone(&busy)
        .try_lock_owned()
        .expect("a fresh preparation lock is free");
    agents
        .preparing
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(run_id, Preparing { cancel, busy });
    drop(state);
    Dispatched {
        reply: reply_ok(request_id, result),
        turn: Some(turn),
        release: Release(Some(Box::new(Prepare {
            agents: Arc::clone(agents),
            context: Arc::clone(context),
            payload,
            cancelled,
            busy: guard,
        }))),
    }
}

/// Runs a spawn's preparation and launch under one deadline. The deadline and a cancel each stop
/// the wait. An abandoned blocking plan is joined before the failure, so its files settle first.
#[cfg(unix)]
async fn prelaunch(
    agents: &Arc<NodeAgents>,
    context: &Arc<LaunchContext>,
    payload: &SpawnPayload,
    mut cancelled: watch::Receiver<bool>,
) -> Result<(), LaunchFailure> {
    // Biased order makes the deadline win a tie with the stage's own timers.
    let deadline = tokio::time::sleep(PREPARE_TIMEOUT);
    tokio::pin!(deadline);
    let checks = cancelled.clone();
    let cwd = tokio::select! {
        biased;
        () = &mut deadline => return Err(timeout_failure()),
        () = cancel_recorded(&mut cancelled) => return Err(cancelled_failure()),
        cwd = prepare(agents, context, payload, &checks) => cwd?,
    };
    if *cancelled.borrow() {
        return Err(cancelled_failure());
    }
    let prompt = tokio::select! {
        biased;
        () = &mut deadline => return Err(timeout_failure()),
        () = cancel_recorded(&mut cancelled) => return Err(cancelled_failure()),
        prompt = async {
            let warning = code_index::warning(&agents.home, context, payload, &cwd).await?;
            match code_index::hub_prompt(agents, payload, &warning).await {
                Ok(prompt) => Some(prompt),
                Err(_) => {
                    tracing::warn!(run_id = %payload.run_id, "Code-index warning relay failed");
                    Some(crate::nodes::code_index_warning::warning_prompt(
                        &payload.prompt,
                        &warning.message,
                    ))
                }
            }
        } => prompt,
    };
    let prepared = prompt.map(|prompt| SpawnPayload {
        prompt,
        ..payload.clone()
    });
    let payload = prepared.as_ref().unwrap_or(payload);
    let mut plan = spawn_plan(agents, context, &payload.run_id, payload, &cwd);
    let (argv, env) = tokio::select! {
        biased;
        () = &mut deadline => {
            let _ = (&mut plan).await;
            return Err(timeout_failure());
        }
        () = cancel_recorded(&mut cancelled) => {
            let _ = (&mut plan).await;
            return Err(cancelled_failure());
        }
        joined = &mut plan => joined.map_err(|error| {
            LaunchFailure::new(ExitReason::PrepareFailed, format!("prepare task: {error}"))
        })??,
    };
    start_planned(agents, payload, &payload.run_id, &cwd, argv, env).await?;
    #[cfg(unix)]
    super::codex_prompt::schedule(agents, payload);
    Ok(())
}

#[cfg(unix)]
fn timeout_failure() -> LaunchFailure {
    LaunchFailure::new(ExitReason::PrepareTimeout, "preparation timed out")
}

/// Resolves once a cancel is recorded. The watch guard drops here, so no select output holds it
/// across an await; that output would make the preparation future unsendable.
#[cfg(unix)]
async fn cancel_recorded(cancelled: &mut watch::Receiver<bool>) {
    let _ = cancelled.wait_for(|cancel| *cancel).await;
}

/// Prepares the workspace and returns the launch cwd.
#[cfg(unix)]
async fn prepare(
    agents: &Arc<NodeAgents>,
    context: &LaunchContext,
    payload: &SpawnPayload,
    cancel: &watch::Receiver<bool>,
) -> Result<PathBuf, LaunchFailure> {
    let planned = {
        let (run_id, project_id) = (payload.run_id.clone(), payload.project_id.clone());
        let source_root = PathBuf::from(&payload.source_root);
        let (workspace, home) = (payload.workspace.clone(), agents.home.clone());
        tokio::task::spawn_blocking(move || {
            plan_workspace(&run_id, &project_id, &source_root, &workspace, &home)
        })
        .await
        .map_err(|error| LaunchFailure::new(ExitReason::PrepareFailed, format!("{error}")))?
        .map_err(|error| LaunchFailure::new(ExitReason::PrepareFailed, format!("{error:#}")))?
    };
    let Some(record) = planned else {
        return Ok(PathBuf::from(&payload.source_root));
    };
    let hooks_dir = agents.home.join("hooks");
    let claude_json = context.home.join(".claude.json");
    let uv = super::executable::find_on_path(&context.path_env, "uv");
    let env = RepairEnv {
        home: &agents.home,
        hooks_dir: &hooks_dir,
        claude_json: &claude_json,
        uv: uv.as_deref(),
        seed_timeout: SEED_TIMEOUT,
    };
    let cancelled = || *cancel.borrow();
    let prepared = workspace::prepare(
        agents,
        &payload.run_id,
        &record,
        &payload.provider,
        &env,
        &cancelled,
    )
    .await;
    match prepared {
        Ok(()) => Ok(record.path.clone()),
        Err(error) => Err(prepare_failure(cancel, &error)),
    }
}

/// A cancel that landed during preparation reports `cancelled`; any other failure reports
/// `prepare_failed`.
#[cfg(unix)]
fn prepare_failure(cancel: &watch::Receiver<bool>, error: &anyhow::Error) -> LaunchFailure {
    if *cancel.borrow() {
        LaunchFailure::new(ExitReason::Cancelled, format!("{error:#}"))
    } else {
        LaunchFailure::new(ExitReason::PrepareFailed, format!("{error:#}"))
    }
}

/// Records the cancel fence in arrival order, so a spawn after this point is refused. A cancel for
/// a known run takes that run's turn.
#[cfg(unix)]
async fn cancel(agents: &Arc<NodeAgents>, request_id: String, payload: CancelPayload) -> Admitted {
    let run_id = payload.run_id;
    let signal = match payload.signal {
        CancelSignal::Term => KillSignal::Term,
        CancelSignal::Kill => KillSignal::Kill,
    };
    let (known, turn) = {
        let mut state = agents.state.lock().await;
        // Taken under the state lock, so the run's turns follow the order its admissions commit.
        let turn = agents.lanes.enter(&run_id);
        let current = state.runs.get(&run_id);
        if let (Some(requested), Some(current)) = (payload.terminal_id.as_deref(), current)
            && requested != current.terminal_id
        {
            let reply = reply_err(
                &request_id,
                "terminal_mismatch",
                "the run has a different recorded terminal",
                Stage::None,
            );
            return Admitted::Answered(Dispatched::held(reply, turn));
        }
        let known = current.is_some();
        let mut next = state.clone();
        next.cancelled.insert(run_id.clone(), now_ms());
        if let Err(error) = next.commit(&agents.home, &agents.changed) {
            let message = format!("record cancel: {error:#}");
            let reply = reply_err(&request_id, "command_failed", message, Stage::None);
            return Admitted::Answered(Dispatched::held(reply, turn));
        }
        *state = next;
        (known, turn)
    };
    if !known {
        let reply = reply_err(
            &request_id,
            "not_found",
            "no run has this run_id",
            Stage::None,
        );
        return Admitted::Answered(Dispatched::held(reply, turn));
    }
    Admitted::Cancel {
        agents: Arc::clone(agents),
        request_id,
        run_id,
        signal,
        turn,
    }
}

/// Stops a run. A launched run is signalled. A run still preparing has its preparation stopped,
/// and the reply reads the phase the run settled in.
#[cfg(unix)]
async fn cancel_turn(
    agents: &Arc<NodeAgents>,
    request_id: &str,
    run_id: &str,
    signal: KillSignal,
) -> Value {
    if let Some(host) = launched_host(agents, run_id).await {
        return stop_launched(agents, request_id, &host, signal).await;
    }
    let preparing = {
        let tasks = agents
            .preparing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        tasks.get(run_id).map(|entry| {
            entry.cancel.send_replace(true);
            Arc::clone(&entry.busy)
        })
    };
    if let Some(busy) = preparing {
        drop(busy.lock().await);
    }
    match launched_host(agents, run_id).await {
        Some(host) => stop_launched(agents, request_id, &host, signal).await,
        None => reply_ok(request_id, json!({"stopped": true})),
    }
}

/// The host terminal of a run that has launched.
#[cfg(unix)]
async fn launched_host(agents: &NodeAgents, run_id: &str) -> Option<String> {
    let state = agents.state.lock().await;
    state
        .runs
        .get(run_id)
        .filter(|run| matches!(run.phase, RunPhase::Launched))
        .and_then(|run| run.host_terminal_id.clone())
}

#[cfg(unix)]
async fn stop_launched(
    agents: &Arc<NodeAgents>,
    request_id: &str,
    host_terminal_id: &str,
    signal: KillSignal,
) -> Value {
    let killed = agents
        .host
        .call(|client| {
            let host = host_terminal_id.to_owned();
            Box::pin(async move { client.kill_signal(&host, CANCEL_GRACE_MS, signal).await })
        })
        .await;
    reply_ok(request_id, json!({"stopped": killed.is_ok()}))
}

/// Admits a terminal write to its run's lane. Writes to one run run in arrival order; a failed
/// write is never replayed.
#[cfg(unix)]
async fn write(agents: &Arc<NodeAgents>, request_id: String, payload: WritePayload) -> Admitted {
    if let Err(message) = check_prompt_identity(&payload) {
        return answered(reply_err(
            &request_id,
            "invalid_payload",
            message,
            Stage::None,
        ));
    }
    let owner = agents
        .state
        .lock()
        .await
        .runs
        .iter()
        .find(|(_, run)| run.terminal_id == payload.terminal_id)
        .map(|(run_id, _)| run_id.clone());
    let Some(run_id) = owner else {
        return answered(reply_err(
            &request_id,
            "not_found",
            "no run owns this terminal",
            Stage::None,
        ));
    };
    let turn = agents.lanes.enter(&run_id);
    Admitted::Write {
        agents: Arc::clone(agents),
        request_id,
        run_id,
        payload,
        turn,
    }
}

#[cfg(unix)]
async fn write_turn(
    agents: &Arc<NodeAgents>,
    request_id: &str,
    run_id: &str,
    payload: &WritePayload,
) -> Value {
    let host = match agents.state.lock().await.runs.get(run_id) {
        None => return reply_err(request_id, "not_found", "run has settled", Stage::None),
        Some(run) => run.host_terminal_id.clone(),
    };
    let Some(host_terminal_id) = host else {
        let message = "run has no host terminal yet";
        return reply_err(request_id, "command_failed", message, Stage::None);
    };
    if let Some(expected) = payload.fingerprint.as_deref() {
        // Capture, compare and write share this run's turn, so no answer lands on a prompt
        // that moved after its capture.
        match capture_prompt_pane(agents, &host_terminal_id).await {
            Err(error) => {
                let message = format!("pane capture failed: {error}");
                return reply_err(request_id, "command_failed", message, Stage::None);
            }
            Ok(pane) if pane_fingerprint(&pane) != expected => {
                let message = "the live prompt changed since the attention item was raised";
                return reply_err(request_id, "prompt_changed", message, Stage::None);
            }
            Ok(_) => {}
        }
    }
    let request = WriteRequest {
        host_terminal_id,
        kind: terminal_kind(payload.kind),
        data: payload.data.clone().into_bytes(),
        submit: Some(payload.submit),
    };
    match agents.host.write_once(&request).await {
        Ok(_) => reply_ok(request_id, json!({})),
        Err(ControlError::NotSent(error)) => reply_err(
            request_id,
            "command_failed",
            format!("write not sent: {error}"),
            Stage::None,
        ),
        Err(error) => reply_err(
            request_id,
            "command_failed",
            format!("write failed after send: {error}"),
            Stage::Partial,
        ),
    }
}

/// A remote attention answer names its prompt with a nonempty `attention_id` and the prompt's
/// lowercase 64-hex pane fingerprint. Both are sent or neither is.
#[cfg(unix)]
fn check_prompt_identity(payload: &WritePayload) -> Result<(), &'static str> {
    match (
        payload.attention_id.as_deref(),
        payload.fingerprint.as_deref(),
    ) {
        (None, None) => Ok(()),
        (Some(attention_id), Some(fingerprint))
            if !attention_id.is_empty()
                && fingerprint.len() == 64
                && fingerprint
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) =>
        {
            Ok(())
        }
        _ => Err(
            "attention_id and fingerprint go together: a nonempty attention_id \
                  and a lowercase 64-hex fingerprint",
        ),
    }
}

/// The pane text a guarded answer is checked against, captured with the window Python's
/// attention respond uses (`src/gobby/servers/routes/attention.py:813`, `:838`).
#[cfg(unix)]
async fn capture_prompt_pane(
    agents: &NodeAgents,
    host_terminal_id: &str,
) -> Result<String, ControlError> {
    let host_terminal_id = host_terminal_id.to_owned();
    agents
        .host
        .call(move |client| {
            let host_terminal_id = host_terminal_id.clone();
            Box::pin(async move {
                client
                    .snapshot(
                        &host_terminal_id,
                        "text",
                        PROMPT_PANE_BYTES,
                        PROMPT_PANE_LINES,
                    )
                    .await
                    .map(|snapshot| snapshot.text)
            })
        })
        .await
}

#[cfg(unix)]
fn terminal_kind(kind: WriteKind) -> TerminalWriteKind {
    match kind {
        WriteKind::Text => TerminalWriteKind::Text,
        WriteKind::Key => TerminalWriteKind::Key,
        WriteKind::Input => TerminalWriteKind::Input,
        WriteKind::Paste => TerminalWriteKind::Paste,
    }
}

fn invalid_payload(request_id: &str, error: &serde_json::Error) -> Value {
    reply_err(
        request_id,
        "invalid_payload",
        error.to_string(),
        Stage::None,
    )
}

fn reply_ok(request_id: &str, result: Value) -> Value {
    json!({
        "type": "reply",
        "v": CONTRACT_VERSION,
        "request_id": request_id,
        "ok": true,
        "result": result,
    })
}

fn reply_err(request_id: &str, code: &str, message: impl Into<String>, stage: Stage) -> Value {
    json!({
        "type": "reply",
        "v": CONTRACT_VERSION,
        "request_id": request_id,
        "ok": false,
        "error": {"code": code, "message": message.into(), "stage": stage},
    })
}

#[cfg(not(unix))]
async fn spawn(
    _agents: &Arc<NodeAgents>,
    _context: &Arc<LaunchContext>,
    request_id: &str,
    _payload: SpawnPayload,
) -> Admitted {
    answered(unsupported_platform(request_id))
}

#[cfg(not(unix))]
async fn cancel(
    _agents: &Arc<NodeAgents>,
    request_id: String,
    _payload: CancelPayload,
) -> Admitted {
    answered(unsupported_platform(&request_id))
}

#[cfg(not(unix))]
async fn write(_agents: &Arc<NodeAgents>, request_id: String, _payload: WritePayload) -> Admitted {
    answered(unsupported_platform(&request_id))
}

#[cfg(not(unix))]
fn unsupported_platform(request_id: &str) -> Value {
    reply_err(
        request_id,
        "unsupported_platform",
        "node agent launch and terminal control are unavailable on this platform",
        Stage::None,
    )
}
