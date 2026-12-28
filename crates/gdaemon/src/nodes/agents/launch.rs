//! Provider launch, exits and host reconciliation for node-local agent runs.
#[cfg(unix)]
#[path = "launch/artifacts.rs"]
pub(super) mod artifacts;
#[path = "launch/private_stdin.rs"]
mod private_stdin;

pub use private_stdin::dispatch_private_stdin;
#[cfg(all(test, unix))]
use private_stdin::exec_with_private_stdin;

use super::sandbox::runtime::SrtInstallation;
#[cfg(unix)]
use super::{
    NodeAgents,
    agy_gate::ensure_agy_support,
    code_index,
    executable::find_on_path,
    provider_command::build_command,
    provider_env::{EnvInputs, build_env, insert_identity, merge_spawn_path},
    repair::require_mcp,
    sandbox::{
        PolicyInputs, explicit_provider_controls, operator_bootstrap_path,
        runtime::{SandboxLaunch, preflight, prepare_launch_assets},
    },
    state::{AgentState, ExitRecord, RunPhase, WorkspaceRecord},
    trust::seed_trust,
    workspace,
};
#[cfg(unix)]
use crate::node_commands::{ExitReason, ReportExit, SpawnMode, SpawnPayload};
#[cfg(unix)]
use gobby_terminals::control::{ControlError, EventCursor, HostEventKind, SpawnRequest};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
#[cfg(unix)]
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions, Permissions},
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
#[cfg(unix)]
use tokio::task::JoinHandle;

/// The node-level inputs a launch takes besides the payload.
#[derive(Debug, Clone)]
pub struct LaunchContext {
    /// The verified SRT install the chokepoint wraps with.
    pub installation: SrtInstallation,
    /// The node's own front door, which becomes the agent's `GOBBY_DAEMON_URL`.
    pub front_door_url: String,
    /// The user's home: provider trust stores and the sandbox home.
    pub home: PathBuf,
    /// The `PATH` the provider and `agy` binaries are found on.
    pub path_env: String,
    /// The node's ambient environment, which the native env policy filters.
    pub ambient: BTreeMap<String, String>,
    /// 2.4's cache variables for this run.
    pub cache_env: BTreeMap<String, String>,
    pub daemon_port: u16,
    pub websocket_port: u16,
    /// `sys.platform` spelling of the host: `darwin` or `linux`.
    pub platform: String,
}

/// Why a launch did not start a child.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(unix)]
pub struct LaunchFailure {
    pub reason: ExitReason,
    pub detail: String,
    /// The host may have started the child, so its tree is kept for the completion owner.
    pub maybe_launched: bool,
}

#[cfg(unix)]
impl LaunchFailure {
    pub(super) fn new(reason: ExitReason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
            maybe_launched: false,
        }
    }
}

/// The commit deadline Python arms for a spawn.
#[cfg(unix)]
const COMMIT_DEADLINE_MS: u64 = 30_000;
/// The initial pane size Python's frame client sets.
#[cfg(unix)]
const INITIAL_COLS: u16 = 80;
#[cfg(unix)]
const INITIAL_ROWS: u16 = 24;
/// The exit watcher's pause before it reconnects.
#[cfg(unix)]
const WATCH_RETRY: Duration = Duration::from_secs(1);

/// Prepares, spawns and commits one run's provider terminal and records it as launched. A
/// failure leaves the run in `runs`; the caller settles it as the run's exit.
#[cfg(unix)]
pub async fn launch_with(
    agents: &Arc<NodeAgents>,
    context: &LaunchContext,
    run_id: &str,
    payload: &SpawnPayload,
    cwd: &Path,
) -> Result<(), LaunchFailure> {
    match launch_steps(agents, context, run_id, payload, cwd).await {
        Ok(()) => Ok(()),
        Err(failure) => Err(record_failure(agents, run_id, failure).await),
    }
}

#[cfg(unix)]
async fn launch_steps(
    agents: &Arc<NodeAgents>,
    context: &LaunchContext,
    run_id: &str,
    payload: &SpawnPayload,
    cwd: &Path,
) -> Result<(), LaunchFailure> {
    let prepared = code_index::warning(&agents.home, context, payload, cwd)
        .await
        .map(|warning| SpawnPayload {
            prompt: crate::nodes::code_index_warning::warning_prompt(
                &payload.prompt,
                &warning.message,
            ),
            ..payload.clone()
        });
    let payload = prepared.as_ref().unwrap_or(payload);
    let plan = spawn_plan(agents, context, run_id, payload, cwd);
    let (argv, env) = plan.await.map_err(|error| {
        LaunchFailure::new(ExitReason::PrepareFailed, format!("prepare task: {error}"))
    })??;
    start_planned(agents, payload, run_id, cwd, argv, env).await
}

#[cfg(unix)]
type Plan = (Vec<String>, BTreeMap<String, String>);

/// Starts a launch's blocking plan on the blocking pool. The caller joins the handle, so an
/// abandoned plan finishes before its run is cleaned up.
#[cfg(unix)]
pub(super) fn spawn_plan(
    agents: &NodeAgents,
    context: &LaunchContext,
    run_id: &str,
    payload: &SpawnPayload,
    cwd: &Path,
) -> JoinHandle<Result<Plan, LaunchFailure>> {
    let (gobby_home, owned_context, owned_run_id, owned_payload, owned_cwd) = (
        agents.home.clone(),
        context.clone(),
        run_id.to_owned(),
        payload.clone(),
        cwd.to_owned(),
    );
    // The agy probe, the file writes and the chokepoint block, so they run off the async workers.
    tokio::task::spawn_blocking(move || {
        prepare(
            &gobby_home,
            &owned_context,
            &owned_run_id,
            &owned_payload,
            &owned_cwd,
        )
        // Only a launch on the hub's own machine records the socket root.
        .map(|(argv, env, _)| (argv, env))
    })
}

/// Starts the planned child and records it as launched. A cancel committed before the run is
/// recorded as launched stops the launch: a prepared child is aborted and the run settles
/// unlaunched.
#[cfg(unix)]
pub(super) async fn start_planned(
    agents: &Arc<NodeAgents>,
    payload: &SpawnPayload,
    run_id: &str,
    cwd: &Path,
    argv: Vec<String>,
    env: BTreeMap<String, String>,
) -> Result<(), LaunchFailure> {
    if agents.state.lock().await.cancelled.contains_key(run_id) {
        return Err(cancelled_failure());
    }
    let host_terminal_id = start_child(agents, payload, run_id, cwd, argv, env).await?;
    match record_launched(agents, run_id, &host_terminal_id).await {
        Ok(true) => Ok(()),
        // A cancel landed while the commit was in flight. The commit launched the child and the run
        // is recorded as launched, so the cancel's own turn stops it with the requested signal.
        Ok(false) => Err(cancelled_failure()),
        Err(error) => {
            // The child is live but unrecorded, so it is killed rather than left unowned. The
            // commit already launched it, so its tree is kept for its owner.
            let abort = abort_child(agents, &host_terminal_id).await;
            let mut failure = LaunchFailure::new(
                ExitReason::LaunchFailed,
                format!("record launch: {error}{abort}"),
            );
            failure.maybe_launched = true;
            Err(failure)
        }
    }
}

/// The failure for a run cancelled before its child started.
#[cfg(unix)]
pub(super) fn cancelled_failure() -> LaunchFailure {
    LaunchFailure::new(ExitReason::Cancelled, "preparation cancelled")
}

/// Aborts the child of a run a cancel stopped before launch, and reports the run cancelled.
#[cfg(unix)]
async fn abort_cancelled(agents: &NodeAgents, host_terminal_id: &str) -> LaunchFailure {
    let abort = abort_child(agents, host_terminal_id).await;
    LaunchFailure::new(
        ExitReason::Cancelled,
        format!("preparation cancelled{abort}"),
    )
}

/// A prepared launch: the argv, the env, and the run's granted Unix socket root.
#[cfg(unix)]
type Prepared = (Vec<String>, BTreeMap<String, String>, Option<String>);

/// The blocking half of a launch: the agy gate, trust, the prompt file, the chokepoint, and the
/// provider's argv and env.
#[cfg(unix)]
pub(crate) fn prepare(
    gobby_home: &Path,
    context: &LaunchContext,
    run_id: &str,
    payload: &SpawnPayload,
    cwd: &Path,
) -> Result<Prepared, LaunchFailure> {
    if matches!(
        payload.workspace.mode,
        SpawnMode::Worktree | SpawnMode::Clone
    ) {
        require_mcp(
            cwd,
            &payload.provider,
            gobby_home,
            &context.home.join(".claude.json"),
        )
        .map_err(prepare_error)?;
    }
    if let Some(refusal) = artifacts::droid_refusal(payload) {
        return Err(LaunchFailure::new(ExitReason::PrepareFailed, refusal));
    }
    if payload.provider == "agy" {
        ensure_agy_support(&context.path_env, cwd)
            .map_err(|refusal| LaunchFailure::new(ExitReason::PrepareFailed, refusal))?;
    }
    prepare_plan(gobby_home, context, run_id, payload, cwd)
}

#[cfg(unix)]
fn prepare_plan(
    gobby_home: &Path,
    context: &LaunchContext,
    run_id: &str,
    payload: &SpawnPayload,
    cwd: &Path,
) -> Result<Prepared, LaunchFailure> {
    let private_prompt = payload.prompt_transport.is_some() && !payload.prompt.is_empty();
    if let Err(error) = seed_trust(&payload.provider, &context.home, cwd) {
        // A trust store that cannot be written only warns; the launch goes on.
        tracing::warn!(
            target: "gobby.nodes.agents",
            "warning: {} trust seed failed: {error:#}",
            payload.provider
        );
    }
    let prompt_file = write_prompt_file(gobby_home, run_id, &payload.prompt)?;
    let inputs = policy_inputs(gobby_home, context, run_id, payload, cwd, &prompt_file);
    let (sandbox, provider_env) = sandbox_from_inputs(
        inputs,
        &prompt_file,
        &context.installation,
        |sandbox| {
            let provider_env = build_env(
                payload,
                &EnvInputs {
                    cwd,
                    gobby_home,
                    front_door_url: &context.front_door_url,
                    prompt_file: &prompt_file,
                    cache_env: &context.cache_env,
                    sandbox_launch: &sandbox,
                    ambient: &context.ambient,
                },
            )
            .map_err(prepare_error)?;
            if payload.provider == "codex" && context.ambient.contains_key("CODEX_HOME") {
                tracing::warn!(target: "gobby.nodes.agents", "Ambient CODEX_HOME is used only for sandbox policy");
            }
            preflight(&sandbox, cwd, &provider_env.env).map_err(|error| {
                LaunchFailure::new(ExitReason::PrepareFailed, error.to_string())
            })?;
            Ok((sandbox, provider_env))
        },
    )?;
    let mut command = build_command(payload, cwd, gobby_home, &sandbox, &provider_env.env)
        .map_err(prepare_error)?;
    if artifacts::uses_droid_settings(payload) {
        let unavailable =
            || LaunchFailure::new(ExitReason::PrepareFailed, "droid_settings_file_unavailable");
        let assets = sandbox.settings.parent().ok_or_else(unavailable)?;
        let settings = artifacts::write_droid_settings(gobby_home, run_id, assets)
            .map_err(|_| unavailable())?;
        command.extend(["--settings".into(), settings]);
    }
    if private_prompt
        && payload.provider == "grok"
        && payload.execution_mode.as_deref() != Some("interactive")
    {
        let unavailable =
            || LaunchFailure::new(ExitReason::PrepareFailed, "grok_prompt_file_unavailable");
        let prompt = sandbox
            .settings
            .parent()
            .ok_or_else(unavailable)?
            .join("prompt.md");
        open_private_prompt(&prompt).map_err(|_| unavailable())?;
        command.extend([
            "--prompt-file".into(),
            prompt.to_str().ok_or_else(unavailable)?.into(),
        ]);
    }
    let mut argv = wrap_with_prefix(&sandbox, &provider_env.argv_prefix, &command);
    if private_prompt
        && payload.provider == "agy"
        && payload.execution_mode.as_deref() != Some("interactive")
    {
        let failure =
            || LaunchFailure::new(ExitReason::PrepareFailed, "prompt_stdin_prepare_failed");
        let daemon = std::env::current_exe()
            .and_then(fs::canonicalize)
            .map_err(|_| failure())?;
        let stdin = private_stdin_path(gobby_home, run_id).ok_or_else(failure)?;
        let mut prefix = vec![
            daemon.to_str().ok_or_else(failure)?.to_owned(),
            private_stdin::COMMAND.into(),
            stdin.to_str().ok_or_else(failure)?.to_owned(),
        ];
        let line = serde_json::json!({
            "event": "user",
            "message": { "content": payload.prompt },
        });
        let parent = stdin.parent().ok_or_else(failure)?;
        write_private(parent, &stdin, &format!("{line}\n")).map_err(|_| failure())?;
        prefix.extend(argv);
        argv = prefix;
    }
    Ok((argv, provider_env.env, sandbox.run_socket_root))
}

#[cfg(unix)]
fn prepare_error(error: anyhow::Error) -> LaunchFailure {
    LaunchFailure::new(ExitReason::PrepareFailed, format!("{error:#}"))
}

/// Keeps the original prompt through sandbox preparation and removes it before returning. A failed
/// removal is appended to a preparation failure, which keeps its reason.
#[cfg(unix)]
fn sandbox_from_inputs<T>(
    inputs: anyhow::Result<PolicyInputs>,
    prompt_file: &Path,
    installation: &SrtInstallation,
    finish: impl FnOnce(SandboxLaunch) -> Result<T, LaunchFailure>,
) -> Result<T, LaunchFailure> {
    let prepared = inputs
        .map_err(prepare_error)
        .and_then(|inputs| {
            prepare_launch_assets(&inputs, prompt_file, installation)
                .map_err(|error| LaunchFailure::new(ExitReason::PrepareFailed, error.to_string()))
        })
        .and_then(finish);
    let removed =
        remove_prompt_file(prompt_file).map_err(|error| format!("remove prompt file: {error}"));
    match (prepared, removed) {
        (prepared, Ok(())) => prepared,
        (Ok(_), Err(detail)) => Err(LaunchFailure::new(ExitReason::PrepareFailed, detail)),
        (Err(mut failure), Err(detail)) => {
            failure.detail = format!("{}; {detail}", failure.detail);
            Err(failure)
        }
    }
}

#[cfg(unix)]
fn policy_inputs(
    gobby_home: &Path,
    context: &LaunchContext,
    run_id: &str,
    payload: &SpawnPayload,
    cwd: &Path,
    prompt_file: &Path,
) -> anyhow::Result<PolicyInputs> {
    // Keep ambient inputs available to policy resolution so it can protect configured paths.
    let mut env = context.ambient.clone();
    env.extend(context.cache_env.clone());
    insert_identity(&mut env, payload, &context.front_door_url, prompt_file);
    let extra_path = payload.extra_env.get("PATH");
    anyhow::ensure!(
        extra_path
            .into_iter()
            .chain(env.get("PATH"))
            .any(|path| path.split(':').any(|entry| !entry.is_empty())),
        "sandboxed spawn requires PATH"
    );
    if let Some(path) = extra_path {
        merge_spawn_path(&mut env, path, gobby_home, &context.ambient);
    }
    Ok(PolicyInputs {
        project_name: payload.project_name.clone(),
        provider: payload.provider.clone(),
        sandbox: payload.sandbox.clone(),
        source_root: PathBuf::from(&payload.source_root),
        project_id: payload.project_id.clone(),
        session_id: payload.session_id.clone(),
        workspace: cwd.to_owned(),
        home: context.home.clone(),
        gobby_home: gobby_home.to_owned(),
        build_root: PathBuf::from(&payload.build_root),
        credential_authority_roots: payload
            .credential_authority_roots
            .iter()
            .map(PathBuf::from)
            .collect(),
        env,
        explicit_provider_controls: explicit_provider_controls(&payload.extra_env)?,
        provider_executable: find_on_path(&context.path_env, &payload.provider),
        // Native launches are spawns and resumes, which the Python spawn path grants.
        allow_run_unix_sockets: true,
        daemon_port: context.daemon_port,
        websocket_port: context.websocket_port,
        run_id: run_id.to_owned(),
        prewarm_pre_commit_store: payload.prewarm_pre_commit_store,
        platform: context.platform.clone(),
        darwin_user_dirs: None,
        // From the passwd entry, never the seat HOME: an environment variable cannot redirect it.
        operator_bootstrap: operator_bootstrap_path()?,
        // The payload carries no seat-folder authority, so these grant nothing.
        definition: None,
        session_seq: None,
        epic_seq: None,
        persistent_workspace: false,
        read_all_agent_workspaces: false,
        predecessor_workspace_folders: Vec::new(),
    })
}

/// The sandbox wrapper with the native env prefix between its `--` and the provider. `wrap`
/// replaces the provider's argv[0] with the provider executable, so the prefix goes in after.
#[cfg(unix)]
fn wrap_with_prefix(sandbox: &SandboxLaunch, prefix: &[String], command: &[String]) -> Vec<String> {
    let wrapped = sandbox.wrap(command);
    let (runner, provider) = wrapped.split_at(wrapped.len() - command.len());
    [runner, prefix, provider].concat()
}

/// Spawns the child and commits it, returning its host terminal id. A refused commit aborts the
/// prepared child.
#[cfg(unix)]
async fn start_child(
    agents: &Arc<NodeAgents>,
    payload: &SpawnPayload,
    run_id: &str,
    cwd: &Path,
    argv: Vec<String>,
    env: BTreeMap<String, String>,
) -> Result<String, LaunchFailure> {
    let request = SpawnRequest {
        terminal_id: payload.terminal_id.clone(),
        spawn_key: run_id.to_owned(),
        argv,
        cwd: cwd.display().to_string(),
        env,
        clear_env: false,
        cols: INITIAL_COLS,
        rows: INITIAL_ROWS,
        commit_deadline_ms: COMMIT_DEADLINE_MS,
        reservation_id: None,
        reserve_key: None,
    };
    let prepared = agents
        .host
        .call(|client| {
            let request = request.clone();
            Box::pin(async move { client.spawn(&request).await })
        })
        .await
        .map_err(|error| LaunchFailure::new(ExitReason::LaunchFailed, format!("spawn: {error}")))?;
    let host_terminal_id = prepared.host_terminal_id;
    // The host can report this child's exit during the commit, so the run must name its host
    // terminal before the commit is requested.
    if let Err(error) = record_host(agents, run_id, &host_terminal_id).await {
        let abort = abort_child(agents, &host_terminal_id).await;
        return Err(LaunchFailure::new(
            ExitReason::LaunchFailed,
            format!("record host: {error}{abort}"),
        ));
    }
    let (terminal_id, spawn_key) = (payload.terminal_id.clone(), run_id.to_owned());
    // The host client retries a commit whose reply was lost, so count the requests sent.
    let sent = Arc::new(AtomicUsize::new(0));
    let committed = agents
        .host
        .call(|client| {
            let agents = Arc::clone(agents);
            let (terminal_id, spawn_key) = (terminal_id.clone(), spawn_key.clone());
            let sent = Arc::clone(&sent);
            Box::pin(async move {
                // Read with the host client held, so a cancel committed while the launch waited
                // for the host stops the commit before the host acts.
                if agents.state.lock().await.cancelled.contains_key(&spawn_key) {
                    return Ok(false);
                }
                sent.fetch_add(1, Ordering::SeqCst);
                client
                    .spawn_commit(&terminal_id, &spawn_key, Some(COMMIT_DEADLINE_MS))
                    .await
                    .map(|()| true)
            })
        })
        .await;
    match committed {
        Ok(true) => Ok(host_terminal_id),
        Ok(false) => {
            // A cancel that stops a retry sends nothing, but an earlier request whose reply was
            // lost may have launched the child, so its tree is kept for its owner.
            let mut failure = abort_cancelled(agents, &host_terminal_id).await;
            failure.maybe_launched = sent.load(Ordering::SeqCst) > 0;
            Err(failure)
        }
        Err(error) => {
            // A refusal to the only request names a commit the host never made. A retry, or any
            // other failure, may have launched the child, so its tree is kept for its owner.
            let refused =
                sent.load(Ordering::SeqCst) == 1 && matches!(error, ControlError::Host { .. });
            let abort = abort_child(agents, &host_terminal_id).await;
            let mut failure = LaunchFailure::new(
                ExitReason::LaunchFailed,
                format!("spawn commit: {error}{abort}"),
            );
            failure.maybe_launched = !refused && sent.load(Ordering::SeqCst) > 0;
            Err(failure)
        }
    }
}

/// Kills a prepared child that will not run. The host has no separate abort, so a kill with
/// zero grace is the abort. The result is a detail suffix, empty when the kill succeeded.
#[cfg(unix)]
async fn abort_child(agents: &NodeAgents, host_terminal_id: &str) -> String {
    let killed = agents
        .host
        .call(|client| {
            let host = host_terminal_id.to_owned();
            Box::pin(async move { client.kill(&host, 0).await })
        })
        .await;
    match killed {
        Ok(()) => String::new(),
        Err(error) => format!("; abort failed: {error}"),
    }
}

/// Names the host terminal of a spawned child on its run. The run stays `Preparing` until the
/// commit succeeds.
#[cfg(unix)]
async fn record_host(
    agents: &NodeAgents,
    run_id: &str,
    host_terminal_id: &str,
) -> Result<(), String> {
    let mut state = agents.state.lock().await;
    let mut next = state.clone();
    let run = next
        .runs
        .get_mut(run_id)
        .ok_or_else(|| "run is no longer accepted".to_owned())?;
    run.host_terminal_id = Some(host_terminal_id.to_owned());
    next.commit(&agents.home, &agents.changed)
        .map_err(|error| format!("{error:#}"))?;
    *state = next;
    Ok(())
}

/// Marks the run launched with its host terminal id, durably, before the in-memory state moves.
/// Records the committed child as the run's launch even when a cancel landed meanwhile: the host
/// already runs the child, so the run owns it. Answers `false` for such a cancel, so the caller
/// reports the run cancelled and the cancel's own turn stops the launched child.
#[cfg(unix)]
async fn record_launched(
    agents: &NodeAgents,
    run_id: &str,
    host_terminal_id: &str,
) -> Result<bool, String> {
    let mut state = agents.state.lock().await;
    let cancelled = state.cancelled.contains_key(run_id);
    let mut next = state.clone();
    let run = next
        .runs
        .get_mut(run_id)
        .ok_or_else(|| "run is no longer accepted".to_owned())?;
    run.phase = RunPhase::Launched;
    run.host_terminal_id = Some(host_terminal_id.to_owned());
    // An exit the watcher saw during the commit settles now that the run is owned.
    if let Some(exit_code) = next.pending_exits.get(run_id).copied() {
        let reason = next.exit_reason(run_id);
        settle(&mut next, run_id, reason, true, exit_code, now_ms());
    }
    next.commit(&agents.home, &agents.changed)
        .map_err(|error| format!("{error:#}"))?;
    *state = next;
    if state
        .runs
        .get(run_id)
        .is_some_and(|run| run.phase == RunPhase::Exited)
    {
        artifacts::retire(&agents.home, run_id);
    }
    Ok(!cancelled)
}

/// Records a failed launch as the run's exit, so a launch that returned never leaves its run
/// owned. The workspace leaves disk before the exit commits, so an observed exit means it is
/// gone; a failed removal stays queued for `retry_removals`. A failed commit reports the
/// unrecorded exit beside the launch failure. A run whose commit returned a child is launched:
/// its exit settles it and keeps the tree, so nothing is rolled back here.
#[cfg(unix)]
pub(super) async fn record_failure(
    agents: &NodeAgents,
    run_id: &str,
    failure: LaunchFailure,
) -> LaunchFailure {
    let launched = agents
        .state
        .lock()
        .await
        .runs
        .get(run_id)
        .is_some_and(|run| matches!(run.phase, RunPhase::Launched | RunPhase::Exited));
    if launched {
        return failure;
    }
    if !failure.maybe_launched {
        artifacts::retire(&agents.home, run_id);
    }
    // A commit whose outcome is unknown may have launched the child, so its tree is never queued
    // for removal. The run settles as launched and its tree stays with the completion owner.
    let queued = if failure.maybe_launched {
        None
    } else {
        let mut state = agents.state.lock().await;
        let mut next = state.clone();
        let queued = next.to_removals(run_id);
        if let Err(error) = next.commit(&agents.home, &agents.changed) {
            return LaunchFailure {
                detail: format!("{}; record exit: {error:#}", failure.detail),
                ..failure
            };
        }
        *state = next;
        queued
    };
    let removed = match queued {
        Some(record) => match workspace::remove(&record).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    target: "gobby.nodes.agents",
                    "gdaemon node: keeping removal record for run {run_id}: {error:#}"
                );
                false
            }
        },
        None => false,
    };
    let mut state = agents.state.lock().await;
    let mut next = state.clone();
    if failure.maybe_launched
        && let Some(run) = next.runs.get_mut(run_id)
    {
        run.prompt_exit_pending = true;
    }
    settle(
        &mut next,
        run_id,
        failure.reason,
        failure.maybe_launched,
        None,
        now_ms(),
    );
    if removed {
        next.removals.remove(run_id);
    }
    match next.commit(&agents.home, &agents.changed) {
        Ok(()) => {
            *state = next;
            failure
        }
        Err(error) => LaunchFailure {
            detail: format!("{}; record exit: {error:#}", failure.detail),
            ..failure
        },
    }
}

/// Writes the prompt to `<gobby_home>/node/prompts/<run_id>.md`: mode 0600 in a 0700 directory.
#[cfg(unix)]
fn write_prompt_file(
    gobby_home: &Path,
    run_id: &str,
    prompt: &str,
) -> Result<PathBuf, LaunchFailure> {
    let directory = gobby_home.join("node/prompts");
    let path = directory.join(format!("{run_id}.md"));
    write_private(&directory, &path, prompt).map_err(|error| {
        LaunchFailure::new(
            ExitReason::PrepareFailed,
            format!("write prompt file: {error}"),
        )
    })?;
    Ok(path)
}

#[cfg(unix)]
fn write_private(directory: &Path, path: &Path, prompt: &str) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    fs::set_permissions(directory, Permissions::from_mode(0o700))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let written = file
        .write_all(prompt.as_bytes())
        .and_then(|()| file.sync_all());
    if written.is_err() {
        let _removed = fs::remove_file(path);
    }
    written
}

#[cfg(unix)]
fn private_stdin_path(home: &Path, run_id: &str) -> Option<PathBuf> {
    artifacts::valid_artifact_id(run_id)
        .then(|| home.join("node/prompts").join(format!("{run_id}.stdin")))
}

#[cfg(unix)]
pub(crate) fn open_private_prompt(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    // SAFETY: geteuid takes no arguments and does not access Rust memory.
    let owner = unsafe { libc::geteuid() };
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.mode() & 0o7777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(std::io::Error::from(ErrorKind::PermissionDenied));
    }
    Ok(file)
}

#[cfg(unix)]
fn remove_prompt_file(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Subscribes to host events and commits an exit for each launched run that ends. Every
/// subscription reconciles once before it reads events. A gap, an epoch change or a lost
/// connection restarts it.
#[cfg(unix)]
pub async fn watch_exits(agents: &NodeAgents) -> anyhow::Result<()> {
    loop {
        if let Err(error) = watch_once(agents).await {
            tracing::warn!(
                target: "gobby.nodes.agents",
                "warning: host exit watch restarting: {error:#}"
            );
        }
        tokio::time::sleep(WATCH_RETRY).await;
    }
}

#[cfg(unix)]
async fn watch_once(agents: &NodeAgents) -> anyhow::Result<()> {
    // A dedicated connection: the event reads block, so they cannot hold the shared host client.
    let mut events = agents.host.connect().await?;
    let subscription = events.subscribe_events(None).await?;
    let mut cursor = EventCursor::start(&subscription);
    reconcile(agents).await?;
    loop {
        let event = events.next_event().await?;
        cursor.accept(&event)?;
        if let HostEventKind::TerminalExited {
            host_terminal_id,
            exit_code,
            ..
        } = &event.kind
        {
            settle_exit(agents, host_terminal_id, exit_code.map(i64::from)).await?;
        }
        cursor.commit(event.seq)?;
    }
}

/// Settles the run that owns `host_terminal_id`, if one does. A launched run settles now; a run
/// still preparing keeps the exit until its launch records it. A cancelled run reports
/// `cancelled`; any other run reports `exited`.
#[cfg(unix)]
async fn settle_exit(
    agents: &NodeAgents,
    host_terminal_id: &str,
    exit_code: Option<i64>,
) -> anyhow::Result<()> {
    let mut state = agents.state.lock().await;
    let owner = state
        .runs
        .iter()
        .find(|(_, run)| run.host_terminal_id.as_deref() == Some(host_terminal_id))
        .map(|(run_id, run)| (run_id.clone(), run.phase));
    let Some((run_id, phase)) = owner else {
        return Ok(());
    };
    let mut next = state.clone();
    match phase {
        RunPhase::Launched => {
            let reason = next.exit_reason(&run_id);
            settle(&mut next, &run_id, reason, true, exit_code, now_ms());
        }
        // The launch has not recorded this run as launched yet; `record_launched` settles it.
        RunPhase::Preparing => {
            next.pending_exits.insert(run_id.clone(), exit_code);
        }
        RunPhase::Exited => {
            next.resolve_prompt_exit(&run_id);
            if next != *state {
                next.commit(&agents.home, &agents.changed)?;
                *state = next;
            }
            artifacts::retire(&agents.home, &run_id);
            return Ok(());
        }
        RunPhase::Accepted => return Ok(()),
    }
    next.commit(&agents.home, &agents.changed)?;
    *state = next;
    if phase == RunPhase::Launched {
        artifacts::retire(&agents.home, &run_id);
    }
    Ok(())
}

/// Settles each launched run whose terminal is absent from the live host's inventory. A present
/// run stays live, including after a host epoch change, because the inventory is the live host.
#[cfg(unix)]
pub async fn reconcile(agents: &NodeAgents) -> anyhow::Result<()> {
    // A list can prove absence only for runs launched before the snapshot.
    // Remember the full record so a replacement under the same ID also survives.
    let eligible: Vec<_> = agents
        .state
        .lock()
        .await
        .runs
        .iter()
        .filter(|(_, run)| matches!(run.phase, RunPhase::Launched | RunPhase::Exited))
        .map(|(run_id, run)| (run_id.clone(), run.clone()))
        .collect();
    let inventory = agents
        .host
        .call(|client| Box::pin(async move { client.list().await }))
        .await?;
    let Some(live): Option<BTreeSet<&str>> = inventory
        .terminals
        .iter()
        .map(|terminal| terminal["terminal_id"].as_str())
        .collect()
    else {
        return Ok(());
    };
    let mut state = agents.state.lock().await;
    let absent: Vec<_> = eligible
        .into_iter()
        .filter(|(run_id, run)| {
            state.runs.get(run_id) == Some(run) && !live.contains(run.terminal_id.as_str())
        })
        .collect();
    if absent.is_empty() {
        return Ok(());
    }
    let mut next = state.clone();
    for (run_id, run) in &absent {
        if run.phase == RunPhase::Launched {
            let reason = next.exit_reason(run_id);
            settle(&mut next, run_id, reason, true, None, now_ms());
        }
        if run.phase == RunPhase::Exited {
            next.resolve_prompt_exit(run_id);
        }
    }
    if next != *state {
        next.commit(&agents.home, &agents.changed)?;
        *state = next;
    }
    for (run_id, _) in absent {
        artifacts::retire(&agents.home, &run_id);
    }
    Ok(())
}

/// Records a run's exit. A launched run stays `Exited`, keeping its workspace record, until a
/// report carrying the exit gets 200. A run that never launched drops now and queues its
/// workspace for removal.
#[cfg(unix)]
fn settle(
    state: &mut AgentState,
    run_id: &str,
    reason: ExitReason,
    launched: bool,
    exit_code: Option<i64>,
    ended_at_ms: u64,
) {
    state.pending_exits.remove(run_id);
    let Some(run) = state.runs.get_mut(run_id) else {
        return;
    };
    let exit = ReportExit {
        run_id: run_id.to_owned(),
        terminal_id: run.terminal_id.clone(),
        launched,
        exit_code,
        reason,
        workspace: run
            .workspace
            .as_ref()
            .filter(|_| launched)
            .map(WorkspaceRecord::report),
        sandbox: None,
    };
    if launched {
        run.phase = RunPhase::Exited;
    } else {
        state.to_removals(run_id);
        state.runs.remove(run_id);
    }
    state.exits.push(ExitRecord { exit, ended_at_ms });
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(unix)]
#[cfg(test)]
#[path = "launch/tests.rs"]
mod tests;
