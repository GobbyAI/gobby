//! Dormant native monitor steps for stuck agents and provider stalls.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};
use gobby_agents::capture::{HOST_DEADLINE, RunTermination, TerminalIncarnation};
use gobby_agents::monitor_checkout::monitor_checkout;
use gobby_agents::monitor_end::{MonitorBinding, end_monitor_run};
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff};
use gobby_agents::runs::{RunReadError, TerminalAction};
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_agents::stuck::{Stuck, find_stuck, is_quiet};
use gobby_agents::termination::TerminationIntent;
use gobby_core::family::ConfigEpoch;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::telemetry::Telemetry;
use gobby_sessions::tail_cursor::read_watchdog;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_terminals::composer_ledger::{ComposerLedger, ComposerRead};
use gobby_terminals::repository::{self, RepositoryError, State, Terminal};
use gobby_terminals::write::verified_submit::{VerifiedWrite, VerifiedWriteGuard};
use gobby_terminals::write::{
    Delivery, Kind, Origin, Refusal, Runtime, Stage, Step, WriteFailure, WriteRequest,
};
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use super::natives::{NativeContext, NativeEntry};
use super::prompt_steps::PromptHost;
use super::run_lease::RunLease;
use super::unhealthy_agents::{SweepHost, SweepOwners, held_terminals, sweep_owners};
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop, agent_monitor, unhealthy_agents};
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::pane_detection::{
    IdleDetector, ManifestSet, PROMPT_PANE_BYTES, PROMPT_PANE_LINES, StallClassifier,
    StallRunState, StallStatus,
};
use crate::run_terminal::{settled_snapshot, slot_is_gone};
use crate::wake_host::NativeComposerLedger;

pub(super) const AUTONOMOUS_STUCK: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "autonomous-stuck-agents",
    Some("agents"),
    false,
    autonomous_stuck_agents,
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const PROVIDER_STALLS: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "provider-stalls",
    Some("agents"),
    false,
    provider_stalls,
)
.cut(unhealthy_agents::CUT, cut_active);

fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

pub(crate) type CheckpointEffect = dyn for<'a> Fn(&'a Pool, &'a Path, Uuid, Option<Uuid>, Uuid) -> BoxFut<'a, anyhow::Result<()>>
    + Send
    + Sync;

/// The Git checkpoint effect receives a path only after the monitor qualifies its ownership.
pub(crate) struct MonitorCheckpoint(pub(crate) Arc<CheckpointEffect>);

/// Supplies wall time alongside the prompt host's monotonic clock.
pub(crate) struct MonitorWallClock(pub(crate) Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>);

pub(crate) fn autonomous_stuck_agents(
    context: &NativeContext<'_>,
) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::Autonomous)
}

pub(crate) fn provider_stalls(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::Provider)
}

#[derive(Clone, Copy)]
enum Work {
    Autonomous,
    Provider,
}

fn step(context: &NativeContext<'_>, work: Work) -> io::Result<Arc<dyn NativeStep>> {
    let missing = |input: &str| io::Error::other(format!("the agent monitor requires {input}"));
    let family = context.family.ok_or_else(|| missing("a family context"))?;
    let pool = family.serve_pool().ok_or_else(|| missing("a serve pool"))?;
    let fence = context.fence.ok_or_else(|| missing("a lease fence"))?;
    let lease = RunLease::new(pool, fence).ok_or_else(|| missing("an armed serve pool"))?;
    let host = family
        .extension::<PromptHost>()
        .ok_or_else(|| missing("a prompt host"))?;
    let machine_id = read_machine_id_from_home(context.home)
        .ok()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| missing("a local machine ID"))?;
    let wall = family
        .extension::<MonitorWallClock>()
        .map(|clock| Arc::clone(&clock.0))
        .unwrap_or_else(|| Arc::new(Utc::now));
    let started = (host.clock)();
    let awake = AwakeClock::new(wall(), started);
    let ops = family.extension::<WorkerOps<WorkerLink>>();
    let owners = sweep_owners(
        ops.as_deref().cloned(),
        family.extension::<SpawnOccupancy>(),
    );
    Ok(Arc::new(MonitorStep {
        work,
        monitor: Arc::new(Monitor {
            lease,
            machine_id,
            host,
            wall,
            started,
            user_home: std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| context.home.to_owned()),
            config: family.subscribe_config(),
            checkpoint: family.extension::<MonitorCheckpoint>(),
            endings: family.extension::<SweepHost>(),
            owners,
            composer: family.extension::<NativeComposerLedger>(),
            completion: family.extension::<Arc<dyn CompletionDelivery>>(),
            state: Mutex::new(AutonomousPass {
                clock: awake,
                remembered: AutonomousState::default(),
            }),
            stalls: Mutex::new(HashMap::new()),
        }),
    }))
}

struct MonitorStep {
    work: Work,
    monitor: Arc<Monitor>,
}

struct Monitor {
    lease: RunLease,
    machine_id: Uuid,
    host: Arc<PromptHost>,
    wall: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    started: Instant,
    user_home: PathBuf,
    config: watch::Receiver<ConfigEpoch>,
    checkpoint: Option<Arc<MonitorCheckpoint>>,
    endings: Option<Arc<SweepHost>>,
    owners: Option<SweepOwners<WorkerOps<WorkerLink>>>,
    composer: Option<Arc<NativeComposerLedger>>,
    completion: Option<Arc<Arc<dyn CompletionDelivery>>>,
    state: Mutex<AutonomousPass>,
    stalls: Mutex<HashMap<Uuid, StallRunState>>,
}

struct AutonomousPass {
    clock: AwakeClock,
    remembered: AutonomousState,
}

struct Ending<'a> {
    action: TerminalAction,
    reason: Option<&'a str>,
    terminal_reason: Option<&'a str>,
    message: &'a str,
}

impl NativeStep for MonitorStep {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let monitor = Arc::clone(&self.monitor);
        let work = self.work;
        Box::pin(self.monitor.lease.clone().run(async move {
            if *stop.0.borrow() {
                return NativeOutcome {
                    ok: true,
                    error: None,
                    next_delay: None,
                    count: Some(0),
                };
            }
            match match work {
                Work::Autonomous => monitor.autonomous_pass().await,
                Work::Provider => monitor.provider_pass().await,
            } {
                Ok(count) => NativeOutcome {
                    ok: true,
                    error: None,
                    next_delay: None,
                    count: Some(count),
                },
                Err(_) => NativeOutcome {
                    ok: false,
                    error: Some("the agent monitor could not complete its pass".into()),
                    next_delay: None,
                    count: None,
                },
            }
        }))
    }
}

impl Monitor {
    async fn autonomous_pass(&self) -> anyhow::Result<u64> {
        let mut state = self.state.lock().await;
        let pool = self.lease.pool();
        let (candidates, manifests) = candidates(pool, self.machine_id, false).await?;
        let held = self.held_for_pass(&candidates).await;
        state
            .remembered
            .retain(&candidates.iter().map(|run| run.id).collect());

        let wall = (self.wall)();
        let monotonic = (self.host.clock)();
        state.clock.observe(wall, monotonic);

        let mut handled = 0;
        for run in candidates {
            let Some(session) = run.session.filter(|_| !run.interactive) else {
                state.remembered.clear(run.id);
                continue;
            };
            match coordinated(pool, session).await {
                Ok(true) => {
                    state.remembered.clear(run.id);
                    continue;
                }
                Ok(false) => {}
                Err(_) => {
                    tracing::warn!(run_id = %run.id, "could not read the run's coordination waits")
                }
            }

            let stuck = find_stuck(pool, session, run.since, wall, |since| {
                state.clock.seconds_since(since)
            })
            .await;
            let stuck = match stuck {
                Ok(Some(stuck)) if !is_quiet(pool, session, &stuck, wall).await => stuck,
                Ok(_) => {
                    state.remembered.clear(run.id);
                    continue;
                }
                Err(error) => {
                    tracing::warn!(run_id = %run.id, error_class = error.class().as_str(), "could not detect stuck progress");
                    continue;
                }
            };
            let fingerprint = Fingerprint::from(&stuck);
            if state.remembered.fingerprints.get(&run.id) == Some(&fingerprint) {
                continue;
            }
            if self
                .in_grace(&run, &stuck, &manifests, &mut state.remembered.grace)
                .await
            {
                continue;
            }

            handled += 1;
            let (layer, reason) = match &stuck {
                Stuck::TaskLoop(found) => (
                    "task_loop",
                    format!(
                        "Task selected {} times without completion",
                        found.selection_count
                    ),
                ),
                Stuck::ToolLoop(found) => (
                    "tool_loop",
                    format!("Tool call repeated {} times", found.call_count),
                ),
                Stuck::Stagnation { seconds } => (
                    "progress_stagnation",
                    format!("No progress events for {seconds:.0} seconds"),
                ),
            };
            tracing::warn!(run_id = %run.id, session_id = %session, layer, %reason, "Autonomous session stuck");
            state.remembered.fingerprints.insert(run.id, fingerprint);
            if let Stuck::Stagnation { seconds } = stuck {
                if let Some(terminal) = self.bound_terminal(&run).await? {
                    self.end_stagnant(&run, &terminal, seconds, &held).await?;
                }
                state.remembered.grace.remove(&run.id);
            } else if self.stuck_enter(&run).await? == EnterResult::Retry {
                state.remembered.fingerprints.remove(&run.id);
            }
        }
        if handled > 0 {
            Telemetry::global().inc_counter(
                "agent_lifecycle_autonomous_stuck_detected_total",
                &[],
                handled,
            );
        }
        Ok(handled)
    }

    async fn provider_pass(&self) -> anyhow::Result<u64> {
        let mut history = self.stalls.lock().await;
        let pool = self.lease.pool();
        let (runs, manifests) = candidates(pool, self.machine_id, true).await?;
        let held = self.held_for_pass(&runs).await;
        let active: HashSet<_> = runs.iter().map(|run| run.id).collect();
        history.retain(|id, _| active.contains(id));
        let mut ended = 0;
        for run in runs {
            match self
                .check_provider(&run, &manifests, &mut history, &held)
                .await
            {
                Ok(true) => ended += 1,
                Ok(false) => {}
                Err(_) => {
                    tracing::warn!(run_id = %run.id, "could not check the run for a provider stall")
                }
            }
        }
        Ok(ended)
    }

    async fn held_for_pass(&self, runs: &[Candidate]) -> Vec<Uuid> {
        let terminals: Vec<_> = runs.iter().map(|run| run.terminal).collect();
        held_terminals(self.owners.as_ref(), &terminals).await
    }

    async fn check_provider(
        &self,
        candidate: &Candidate,
        manifests: &ManifestSet,
        history: &mut HashMap<Uuid, StallRunState>,
        held: &[Uuid],
    ) -> anyhow::Result<bool> {
        let Some(terminal) = self.bound_terminal(candidate).await? else {
            return Ok(false);
        };
        let Some(pane) = self.snapshot(&terminal, 8).await? else {
            return Ok(false);
        };
        let provider = candidate.provider.trim().to_ascii_lowercase();
        let classifier = StallClassifier::new(manifests.for_provider(&provider));
        let sample_time = (self.host.clock)()
            .saturating_duration_since(self.started)
            .as_secs_f64();
        let verdict = classifier.classify(
            history.entry(candidate.id).or_default(),
            sample_time,
            Some(&pane),
            None,
        );
        if verdict.status != StallStatus::ProviderStall {
            return Ok(false);
        }
        let Some(reason) = verdict.reason else {
            return Ok(false);
        };
        tracing::warn!(
            run_id = %candidate.id,
            %reason,
            consecutive_hits = verdict.consecutive_hits,
            "Provider stall confirmed"
        );
        let binding = self.binding(candidate, &terminal);
        self.checkpoint(candidate.id, &binding).await;
        let error = format!(
            "Provider stall: {reason} (provider={}, consecutive_hits={})\n\n{}",
            candidate.provider,
            verdict.consecutive_hits,
            pane.trim(),
        );
        self.end_run(
            candidate,
            &binding,
            Ending {
                action: TerminalAction::Fail,
                reason: Some(&error),
                terminal_reason: None,
                message: "failed",
            },
            held,
        )
        .await
    }

    async fn snapshot(&self, terminal: &Terminal, lines: usize) -> anyhow::Result<Option<String>> {
        let Some(slot) = terminal
            .locator
            .as_ref()
            .and_then(|locator| locator.get("host_terminal_id")?.as_str())
        else {
            return Ok(None);
        };
        let read = async {
            let mut control = self.host.screen.open().await?;
            settled_snapshot(control.as_mut(), slot, PROMPT_PANE_BYTES, lines).await
        };
        match tokio::time::timeout(HOST_DEADLINE, read).await? {
            Ok(snapshot) => Ok(Some(snapshot.text)),
            Err(error) if slot_is_gone(&error) => Ok(Some(String::new())),
            Err(error) => Err(error.into()),
        }
    }

    async fn in_grace(
        &self,
        run: &Candidate,
        stuck: &Stuck,
        manifests: &ManifestSet,
        grace: &mut HashMap<Uuid, (Instant, Duration)>,
    ) -> bool {
        if !matches!(stuck, Stuck::Stagnation { .. }) {
            grace.remove(&run.id);
            return false;
        }
        let now = (self.host.clock)();
        if let Some(&(since, window)) = grace.get(&run.id) {
            return now.saturating_duration_since(since) < window;
        }
        let pane = async {
            let Some(terminal) = self.bound_terminal(run).await? else {
                return Ok::<_, anyhow::Error>(None);
            };
            self.snapshot(&terminal, PROMPT_PANE_LINES).await
        }
        .await;
        let pane = match pane {
            Ok(Some(pane)) => pane,
            Ok(None) => return false,
            Err(_) => {
                tracing::warn!(run_id = %run.id, "could not inspect the stuck run's pane");
                return false;
            }
        };
        let provider = run.provider.trim().to_ascii_lowercase();
        let manifest = manifests.for_provider(&provider);
        let detector = IdleDetector::new(manifest);
        if detector.turn_in_flight_fingerprint(&pane).is_none()
            && detector.unsubmitted_input_fingerprint(&pane).is_none()
        {
            return false;
        }
        let multiplier = if run
            .reasoning
            .as_deref()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("xhigh"))
        {
            5
        } else {
            1
        };
        let config = self.config.borrow();
        let seconds = |key, fallback| {
            config
                .active_values
                .get(key)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(fallback)
        };
        let seconds = seconds("terminals.idle_timeout_seconds", 60)
            .saturating_mul(multiplier)
            .max(seconds("terminals.idle_reprompt_delay_seconds", 300));
        grace.insert(run.id, (now, Duration::from_secs(seconds)));
        true
    }

    async fn checkpoint(&self, run_id: Uuid, binding: &MonitorBinding) {
        let Some(effect) = &self.checkpoint else {
            return;
        };
        let pool = self.lease.pool();
        let result = async {
            let Some(checkout) = monitor_checkout(pool, run_id, binding).await? else {
                return Ok::<_, anyhow::Error>(());
            };
            let path = tokio::fs::canonicalize(checkout.path).await?;
            (effect.0)(
                pool,
                &path,
                checkout.task_id,
                checkout.child_session_id,
                run_id,
            )
            .await
        }
        .await;
        if result.is_err() {
            tracing::warn!(%run_id, "provider-stall checkpoint failed");
        }
    }

    fn binding(&self, run: &Candidate, terminal: &Terminal) -> MonitorBinding {
        MonitorBinding {
            machine_id: self.machine_id,
            child_session_id: run.child,
            started_at: run.started_at,
            terminal: TerminalIncarnation::from(terminal),
        }
    }

    async fn bound_terminal(&self, run: &Candidate) -> Result<Option<Terminal>, RepositoryError> {
        let terminal = self
            .lease
            .pool()
            .read_snapshot(async |tx| repository::get(tx, run.terminal).await)
            .await?;
        Ok(terminal.filter(|terminal| {
            terminal.machine_id == self.machine_id
                && terminal.agent_run_id == Some(run.id)
                && Some(terminal.attempt_generation) == run.attempt
                && matches!(terminal.state, State::Live | State::Pending)
        }))
    }

    async fn end_run(
        &self,
        run: &Candidate,
        binding: &MonitorBinding,
        ending: Ending<'_>,
        held: &[Uuid],
    ) -> anyhow::Result<bool> {
        let Some(host) = &self.endings else {
            return Ok(false);
        };
        let pool = self.lease.pool();
        let port = host.ports.terminal(run.id, binding.terminal.terminal_id);
        let retire = binding
            .child_session_id
            .and_then(|session| host.ports.prepare_session_retirement(session));
        let request = RunTermination {
            intent: TerminationIntent {
                run_id: run.id,
                action: ending.action,
                reason: ending.reason,
                result_prefix: None,
            },
            terminal_reason: ending.terminal_reason,
            close_details: None,
            counters: [0, 0],
            sandbox_violations: None,
            held_terminals: held,
        };
        let ended = end_monitor_run(
            pool,
            port.as_ref(),
            Arc::clone(&host.sessions),
            binding,
            &request,
        )
        .await
        .map_err(|_| anyhow::anyhow!("the selected monitor run could not be ended"))?;
        if let Some(retire) = retire.filter(|_| ended.is_some()) {
            retire();
        }
        if ended.is_some()
            && let Some(delivery) = &self.completion
        {
            let result = delivery
                .deliver_completion(CompletionHandoff::Existing {
                    run_id: run.id,
                    message: Some(format!("Agent {} {}", run.id, ending.message)),
                })
                .await;
            if result.is_err() {
                tracing::warn!(run_id = %run.id, "monitor completion handoff was refused");
            }
        }
        Ok(ended.is_some())
    }

    async fn current_provider_failure(
        &self,
        run: &Candidate,
        terminal: &Terminal,
    ) -> Option<(String, &'static str)> {
        let child = run.child?;
        let transcript = self
            .lease
            .pool()
            .read_snapshot(async |tx| {
                let row = tx
                    .query_opt(
                        "SELECT COALESCE(NULLIF(source, ''), $3), transcript_path
                           FROM sessions
                          WHERE id = $1 AND machine_id = $2 AND agent_run_id = $4",
                        &[&child, &self.machine_id, &run.provider, &run.id],
                    )
                    .await?;
                Ok::<_, TransactionError>(
                    row.map(|row| (row.get::<_, String>(0), row.get::<_, Option<String>>(1))),
                )
            })
            .await;
        let (source, Some(path)) = transcript.ok().flatten()? else {
            return None;
        };
        let folders = TranscriptFolders::new(&self.user_home, Some(&self.config.borrow()));
        let provider = source.trim().to_ascii_lowercase();
        let snapshot = read_watchdog(&folders, &provider, Path::new(&path)).await?;
        let error = snapshot.current_provider_error()?;
        let timestamp = error.event.timestamp?;
        if timestamp < run.created_at.max(terminal.attempt_started_at) {
            return None;
        }
        let reason = if error.reason() == "usage_limit_exceeded" {
            if (self.wall)() - timestamp > chrono::TimeDelta::seconds(900) {
                return None;
            }
            "provider_quota_exhausted"
        } else {
            "provider_error"
        };
        let mut title = provider;
        title.get_mut(..1)?.make_ascii_uppercase();
        Some((
            format!("{title} provider error: {}", error.reason()),
            reason,
        ))
    }

    async fn end_stagnant(
        &self,
        run: &Candidate,
        terminal: &Terminal,
        seconds: f64,
        held: &[Uuid],
    ) -> anyhow::Result<()> {
        let binding = self.binding(run, terminal);
        let delivered = run.task.is_none()
            && run
                .result
                .as_deref()
                .is_some_and(|result| !result.trim().is_empty());
        if delivered {
            return self
                .end_run(
                    run,
                    &binding,
                    Ending {
                        action: TerminalAction::Complete,
                        reason: None,
                        terminal_reason: None,
                        message: "completed (idle after delivering its result)",
                    },
                    held,
                )
                .await
                .map(|_| ());
        }
        let failure = self.current_provider_failure(run, terminal).await;
        let fallback = format!("autonomous stuck: No progress events for {seconds:.0} seconds");
        let (error, terminal_reason) = failure
            .as_ref()
            .map_or((fallback.as_str(), None), |(error, reason)| {
                (error.as_str(), Some(*reason))
            });
        self.end_run(
            run,
            &binding,
            Ending {
                action: TerminalAction::Fail,
                reason: Some(error),
                terminal_reason,
                message: "failed",
            },
            held,
        )
        .await
        .map(|_| ())
    }

    async fn stuck_enter(&self, run: &Candidate) -> anyhow::Result<EnterResult> {
        let (Some(ledger), Some(route)) = (&self.composer, self.host.route.resolve()) else {
            return Ok(EnterResult::Retain);
        };
        let guard = EnterGuard {
            pool: self.lease.pool(),
            candidate: run,
            machine: self.machine_id,
            ledger: &ledger.0,
        };
        let writer = route.coordinator.lock_verified_submit(run.terminal).await;
        let result = writer
            .write_guarded(
                WriteRequest {
                    terminal_id: run.terminal,
                    action_key: format!("stuck-enter:{}", run.id),
                    origin: Origin::Automatic,
                    step: Step {
                        kind: Kind::Key,
                        payload: "enter".into(),
                        submit: false,
                    },
                    lease: None,
                    idempotency_key: None,
                    fence: None,
                },
                &guard,
            )
            .await;
        match result {
            Err(Refusal::Write(failure)) if failure.stage == Stage::None => Ok(EnterResult::Retry),
            Err(Refusal::TerminalNotFound(_)) => Ok(EnterResult::Retry),
            Ok(_)
            | Err(Refusal::RetiredToken | Refusal::Write(_) | Refusal::RuntimeUnavailable(_)) => {
                Ok(EnterResult::Retain)
            }
            Err(error) => Err(error.into()),
        }
    }
}

#[derive(PartialEq, Eq)]
enum EnterResult {
    Retain,
    Retry,
}

struct EnterGuard<'a> {
    pool: &'a Pool,
    candidate: &'a Candidate,
    machine: Uuid,
    ledger: &'a Arc<Mutex<ComposerLedger>>,
}

impl VerifiedWriteGuard for EnterGuard<'_> {
    fn allows<'a>(&'a self, _: &'a Terminal, _: VerifiedWrite) -> BoxFut<'a, bool> {
        Box::pin(async { true })
    }

    fn dispatch_guarded<'a>(
        &'a self,
        runtime: &'a dyn Runtime,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFut<'a, Option<Result<Delivery, WriteFailure>>> {
        Box::pin(async move {
            let dispatched = AtomicBool::new(false);
            let delivery = self.pool.fenced_transaction(None, async |tx| {
                let run = self.candidate;
                let owned = tx.query_opt(
                    "SELECT 1 FROM agent_runs
                      WHERE id = $1 AND machine_id = $2 AND terminal_id = $3
                        AND started_at IS NOT DISTINCT FROM $4
                        AND child_session_id IS NOT DISTINCT FROM $5
                        AND status IN ('queued', 'pending', 'running')
                        AND pending_terminal_action IS NULL
                        AND (resume_metadata_json -> 'reconciliation_pending') IS DISTINCT FROM 'true'::jsonb
                        AND COALESCE(resume_metadata_json ->> 'daemon_stop_resume_phase', '')
                            NOT IN ('prepared', 'launch_requested', 'runtime_persisted')
                        AND (resume_metadata_json ->> 'execution_mode') IS DISTINCT FROM 'interactive'
                      FOR UPDATE",
                    &[&run.id, &self.machine, &run.terminal, &run.started_at, &run.child],
                ).await?.is_some();
                if !owned {
                    return Ok::<_, RepositoryError>(None);
                }
                let Some(current) = repository::get_for_update(tx, terminal.id).await?.filter(|current| {
                    current.machine_id == self.machine
                        && current.agent_run_id == Some(run.id)
                        && Some(current.attempt_generation) == run.attempt
                        && current.state == State::Live
                }) else {
                    return Ok(None);
                };
                let Some(epoch) = current.host_epoch.as_deref() else { return Ok(None); };
                let terminal_id = current.id.to_string();

                // The write coordinator holds the terminal lock. The runtime also checks
                // the sampled input revision so queued host input cannot cross this gate.
                let revision = {
                    let ledger = self.ledger.lock().await;
                    if !matches!(ledger.read_for_delivery(&terminal_id), ComposerRead::Empty | ComposerRead::Held { .. }) {
                        return Ok(None);
                    }
                    ledger.input_revision(&terminal_id, epoch)
                };
                let Some(revision) = revision else { return Ok(None); };
                dispatched.store(true, Ordering::Relaxed);
                Ok(Some(runtime.write_with_input_revision(&current, step, Arc::clone(self.ledger), revision).await))
            }).await;
            match delivery {
                Ok(delivery) => delivery,
                Err(_) if dispatched.load(Ordering::Relaxed) => Some(Ok(Delivery::Uncertain {
                    detail: "Stuck-agent Enter delivery is unconfirmed".into(),
                })),
                Err(_) => None,
            }
        })
    }
}

pub(super) struct Candidate {
    pub id: Uuid,
    pub terminal: Uuid,
    pub provider: String,
    pub session: Option<Uuid>,
    pub child: Option<Uuid>,
    pub task: Option<Uuid>,
    pub result: Option<String>,
    pub reasoning: Option<String>,
    pub started_at: Option<SystemTime>,
    pub created_at: DateTime<Utc>,
    pub attempt: Option<i32>,
    pub since: DateTime<Utc>,
    pub interactive: bool,
}

pub(super) async fn candidates(
    pool: &Pool,
    machine: Uuid,
    provider_order: bool,
) -> Result<(Vec<Candidate>, ManifestSet), RunReadError> {
    let (runs, manifests) = pool.read_snapshot(async |tx| {
        let rows = tx.query(
            "WITH active AS (
                SELECT id, terminal_id, provider, child_session_id, claimed_session_id,
                       parent_session_id, started_at, created_at, resume_metadata_json,
                       task_id, result, requested_reasoning_effort
                  FROM agent_runs
                 WHERE machine_id = $1 AND status IN ('queued', 'pending', 'running')
                 ORDER BY started_at, CASE WHEN $2 THEN id END
                 LIMIT 100
             )
             SELECT active.id, terminal_id, provider,
                    COALESCE(child_session_id, claimed_session_id, parent_session_id),
                    COALESCE(active.started_at, active.created_at),
                    COALESCE(resume_metadata_json ->> 'execution_mode' = 'interactive', false),
                    child_session_id, task_id, result, requested_reasoning_effort, started_at,
                    manifest.content, active.created_at, terminal.attempt_generation
               FROM active
               LEFT JOIN detection_manifests manifest ON manifest.provider_id = lower(btrim(provider))
               LEFT JOIN terminals terminal ON terminal.id = active.terminal_id AND terminal.machine_id = $1
              WHERE terminal_id IS NOT NULL
                AND (resume_metadata_json -> 'reconciliation_pending') IS DISTINCT FROM 'true'::jsonb
                AND COALESCE(resume_metadata_json ->> 'daemon_stop_resume_phase', '')
                    NOT IN ('prepared', 'launch_requested', 'runtime_persisted')
              ORDER BY started_at, CASE WHEN $2 THEN active.id END",
            &[&machine, &provider_order],
        ).await.map_err(TransactionError::from)?;
        let mut runs = Vec::with_capacity(rows.len());
        let mut manifests = HashMap::new();
        for row in rows {
            let since: SystemTime = row.try_get(4)?;
            let created: SystemTime = row.try_get(12)?;
            let provider: String = row.try_get(2)?;
            if let Some(content) = row.try_get::<_, Option<String>>(11)? {
                manifests.insert(provider.trim().to_ascii_lowercase(), content);
            }
            runs.push(Candidate {
                id: row.try_get(0)?,
                terminal: row.try_get(1)?,
                provider,
                session: row.try_get(3)?,
                since: since.into(),
                interactive: row.try_get(5)?,
                child: row.try_get(6)?,
                task: row.try_get(7)?,
                result: row.try_get(8)?,
                reasoning: row.try_get(9)?,
                started_at: row.try_get(10)?,
                created_at: created.into(),
                attempt: row.try_get(13)?,
            });
        }
        Ok::<_, TransactionError>((runs, manifests.into_iter().collect::<Vec<_>>()))
    }).await?;
    let manifests = tokio::task::spawn_blocking(move || ManifestSet::from_rows(&manifests))
        .await
        .unwrap_or_default();
    Ok((runs, manifests))
}

pub(super) async fn coordinated(pool: &Pool, session: Uuid) -> Result<bool, RunReadError> {
    pool.read_snapshot(async |tx| {
        let row = tx
            .query_one(
                "SELECT EXISTS (
                 SELECT 1 FROM coordination_waits w
                 JOIN sessions owner ON owner.id = w.owner_session_id
                WHERE w.waiter_session_id = $1 AND w.outcome = 'waiting'
                  AND w.expires_at > clock_timestamp()
                  AND owner.status NOT IN ('completed', 'cancelled', 'closed', 'expired', 'deleted')
             )",
                &[&session],
            )
            .await
            .map_err(TransactionError::from)?;
        Ok(row.try_get(0).map_err(TransactionError::from)?)
    })
    .await
}

#[derive(Default)]
pub(super) struct AutonomousState {
    pub fingerprints: HashMap<Uuid, Fingerprint>,
    pub grace: HashMap<Uuid, (Instant, Duration)>,
}

impl AutonomousState {
    pub fn retain(&mut self, active: &HashSet<Uuid>) {
        self.fingerprints.retain(|id, _| active.contains(id));
        self.grace.retain(|id, _| active.contains(id));
    }

    pub fn clear(&mut self, id: Uuid) {
        self.fingerprints.remove(&id);
        self.grace.remove(&id);
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum Fingerprint {
    TaskLoop(String),
    ToolLoop(String),
    Stagnation(String),
}

impl From<&Stuck> for Fingerprint {
    fn from(stuck: &Stuck) -> Self {
        match stuck {
            Stuck::TaskLoop(found) => Self::TaskLoop(format!(
                "Task '{}' selected {} times without completion",
                found.task_id, found.selection_count
            )),
            Stuck::ToolLoop(found) => Self::ToolLoop(found.tool_pattern.clone()),
            Stuck::Stagnation { seconds } => {
                Self::Stagnation(format!("No progress events for {seconds:.0} seconds"))
            }
        }
    }
}

/// Accounts for suspend time observed as a forward jump in wall time relative to the host clock.
pub(super) struct AwakeClock {
    last: (DateTime<Utc>, Instant),
    sleeps: VecDeque<(DateTime<Utc>, f64)>,
}

impl AwakeClock {
    pub(super) fn new(wall: DateTime<Utc>, monotonic: Instant) -> Self {
        Self {
            last: (wall, monotonic),
            sleeps: VecDeque::new(),
        }
    }

    pub(super) fn observe(&mut self, wall: DateTime<Utc>, monotonic: Instant) {
        let (previous_wall, previous_monotonic) = self.last;
        let slept = (wall - previous_wall).as_seconds_f64()
            - monotonic
                .saturating_duration_since(previous_monotonic)
                .as_secs_f64();
        if slept >= 5.0 {
            if self.sleeps.len() == 1024 {
                self.sleeps.pop_front();
            }
            self.sleeps.push_back((wall, slept));
        }
        self.last = (wall, monotonic);
    }

    pub(super) fn seconds_since(&self, start: DateTime<Utc>) -> f64 {
        let slept = self
            .sleeps
            .iter()
            .map(|&(woke, span)| span.min((woke - start).as_seconds_f64().max(0.0)))
            .sum::<f64>();
        (self.last.0 - start).as_seconds_f64() - slept
    }
}
