//! The agent monitor's termination retries, initialization timeouts and daemon-stop orphan
//! reaping (#27256). Dormant until their cut is made active.
//!
//! The first carries out the terminations recorded for this machine's runs
//! (`src/gobby/agents/lifecycle_reconciliation.py`), the second ends the runs whose provider
//! never initialized (`check_initialization_timeout` in `src/gobby/agents/agent_health.py`).
//! Neither signals a process: a run that has only a process keeps its intent for the
//! unhealthy-run sweep, which stops the process and ends the run.
//! The orphan pass delegates to the daemon's parked-run cleanup.
//!
//! A run that fails is logged by its run id and the kind of failure, and the next run goes
//! on. No log line carries a pid, a reason, an error's text or terminal output.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_agents::capture::StopFailure;
use gobby_agents::ending_violation_count;
use gobby_agents::init_timeout::{
    InitExit, UninitializedRun, fail_uninitialized_run, record_uninitialized_process,
    stop_uninitialized_run, uninitialized_runs,
};
use gobby_agents::retry::{
    TerminationCandidate, TerminationRetry, retry_termination, termination_candidates,
};
use gobby_agents::runs::RunReadError;
use gobby_agents::session_end_decision::{ClosedTask, closed_task_details};
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_agents::termination::SandboxViolations;
use gobby_agents::unhealthy::failure_kind;
use gobby_agents::unhealthy::process::{
    AgentProcess, ProcessIdentity, ProcessTable, SystemProcesses,
};
use gobby_comms::attachment_send::positive_setting;
use gobby_core::family::ConfigEpoch;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::FenceCapture;
use gobby_sessions::transcript_service::{TranscriptHost, activity_counts};
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

use super::natives::{NativeContext, NativeEntry};
use super::run_lease::RunLease;
use super::unhealthy_agents::{
    SweepHost, SweepOwners, active_terminals, held_terminals, sweep_owners,
};
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop, agent_monitor, unhealthy_agents};
use crate::front_door::hook_execution::lanes::LaneHandles;
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::run_cleanup::RunCleanup;

pub(super) const RECONCILE: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "reconcile-pending-terminations",
    Some("agents"),
    false,
    reconcile,
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const INITIALIZATION_TIMEOUT: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "initialization-timeout",
    Some("agents"),
    false,
    initialization_timeout,
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const DAEMON_STOP_ORPHANS: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "daemon-stop-orphans",
    Some("agents"),
    false,
    daemon_stop_orphans,
)
.cut(unhealthy_agents::CUT, cut_active);

/// The log target of the steps' lines.
const TARGET: &str = "gobby.agents";

/// The most terminations one pass retries, as in Python.
const CANDIDATE_LIMIT: i64 = 100;
const ORPHAN_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

const INIT_TIMEOUT_KEY: &str = "terminals.init_timeout_seconds";

/// The setting's own default, so that a missing value never means no waiting at all.
const INIT_TIMEOUT_DEFAULT: u64 = 120;

/// A step's error when it could not read its runs. The read's own error can quote a row.
const PASS_FAILED: &str = "the agent monitor could not read the runs to end";

fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

/// Builds the step that carries out the terminations recorded for this machine's runs.
pub(crate) fn reconcile(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::Reconcile)
}

/// Builds the step that ends the runs whose provider never initialized.
pub(crate) fn initialization_timeout(
    context: &NativeContext<'_>,
) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::InitializationTimeout)
}

fn daemon_stop_orphans(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::DaemonStopOrphans)
}

#[derive(Clone, Copy)]
enum Work {
    Reconcile,
    InitializationTimeout,
    DaemonStopOrphans,
}

/// Builds a step from the inputs of the unhealthy-run sweep, the lanes' transcript service and
/// the live settings. Refuses when any of them is missing, except the worker ops: without
/// those every terminal is held.
fn step(context: &NativeContext<'_>, work: Work) -> io::Result<Arc<dyn NativeStep>> {
    let refused =
        |what: &str| io::Error::other(format!("ending the monitored runs requires {what}"));
    let fence = context.fence.ok_or_else(|| refused("a lease fence"))?;
    let family = context.family.ok_or_else(|| refused("a family context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| refused("the shared serve pool"))?;
    let lease = RunLease::new(pool, fence)
        .ok_or_else(|| refused("the serve pool armed with the lease fence"))?;
    let host = family
        .extension::<SweepHost>()
        .ok_or_else(|| refused("the daemon's sweep host"))?;
    let cleanup = family
        .extension::<RunCleanup>()
        .ok_or_else(|| refused("the daemon's run cleanup"))?;
    let lanes = family
        .extension::<LaneHandles>()
        .ok_or_else(|| refused("the lane handles"))?;
    let machine_id = read_machine_id_from_home(context.home)
        .ok()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| refused("this machine's id"))?;
    let owners = sweep_owners(
        family
            .extension::<WorkerOps<WorkerLink>>()
            .as_deref()
            .cloned(),
        family.extension::<SpawnOccupancy>(),
    );
    Ok(Arc::new(EndingStep {
        endings: Arc::new(Endings {
            lease,
            host,
            cleanup,
            transcripts: Arc::clone(&lanes.transcripts),
            home: lanes.home.clone(),
            config: family.subscribe_config(),
            machine_id,
            owners,
        }),
        work,
    }))
}

struct EndingStep {
    endings: Arc<Endings>,
    work: Work,
}

impl NativeStep for EndingStep {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let endings = Arc::clone(&self.endings);
        let work = self.work;
        // The lease turns the outcome of a pass that lost it into a failed one.
        Box::pin(self.endings.lease.clone().run(async move {
            let (count, failure) = match work {
                Work::Reconcile => (endings.reconcile().await.ok(), PASS_FAILED),
                Work::InitializationTimeout => (endings.time_out().await.ok(), PASS_FAILED),
                Work::DaemonStopOrphans => (
                    endings
                        .cleanup
                        .reap_daemon_stop_orphans(
                            &endings.host.sessions,
                            endings.machine_id,
                            ORPHAN_MAX_AGE,
                            CANDIDATE_LIMIT,
                        )
                        .await
                        .ok()
                        .map(|count| count as u64),
                    "the agent monitor could not read daemon-stop orphans",
                ),
            };
            let error = count.is_none().then(|| {
                tracing::warn!(target: TARGET, "{failure}");
                failure.to_owned()
            });
            NativeOutcome {
                ok: error.is_none(),
                error,
                next_delay: None,
                count,
            }
        }))
    }
}

struct Endings {
    lease: RunLease,
    host: Arc<SweepHost>,
    cleanup: Arc<RunCleanup>,
    transcripts: Arc<TranscriptHost>,
    home: PathBuf,
    config: watch::Receiver<ConfigEpoch>,
    machine_id: Uuid,
    owners: Option<SweepOwners<WorkerOps<WorkerLink>>>,
}

/// What a retried termination stores beside its intent.
struct Facts {
    counters: [i32; 2],
    close_details: Option<String>,
    sandbox_violations: Option<SandboxViolations>,
}

impl Endings {
    /// Retries this machine's unfinished terminations and returns how many runs it ended. A
    /// run without a terminal is left to the unhealthy-run sweep.
    async fn reconcile(&self) -> Result<u64, RunReadError> {
        let pool = self.lease.pool();
        let candidates = termination_candidates(pool, self.machine_id, CANDIDATE_LIMIT).await?;
        let held = self.held(candidates.is_empty()).await?;
        let mut ended = 0;
        for candidate in &candidates {
            if FenceCapture::current_refused() {
                break;
            }
            let run_id = candidate.run_id;
            let Some(terminal_id) = candidate.terminal_id else {
                tracing::warn!(
                    target: TARGET,
                    %run_id,
                    "a termination without a terminal is left to the unhealthy-run sweep"
                );
                continue;
            };
            match self.retry(candidate, terminal_id, &held).await {
                Ok(true) => {
                    ended += 1;
                    // The retry has handed the run off itself.
                    self.cleanup.clean_run(run_id, false).await;
                }
                Ok(false) => {}
                Err(kind) => tracing::warn!(
                    target: TARGET,
                    %run_id,
                    kind,
                    "a recorded termination could not be carried out"
                ),
            }
        }
        Ok(ended)
    }

    /// Retries one termination and returns whether it ended the run, or the kind of failure.
    async fn retry(
        &self,
        candidate: &TerminationCandidate,
        terminal_id: Uuid,
        held: &[Uuid],
    ) -> Result<bool, &'static str> {
        let facts = self
            .facts(candidate)
            .await
            .map_err(|_| "the run's activity could not be read")?;
        let terminal = self.host.ports.terminal(candidate.run_id, terminal_id);
        let retire = candidate
            .child_session_id
            .and_then(|session| self.host.ports.prepare_session_retirement(session));
        let ended = retry_termination(
            self.lease.pool(),
            terminal.as_ref(),
            self.cleanup.delivery(),
            self.host.sessions.clone(),
            &TerminationRetry {
                candidate,
                counters: facts.counters,
                close_details: facts.close_details.as_deref(),
                sandbox_violations: facts.sandbox_violations,
                held_terminals: held,
            },
        )
        .await
        .map_err(|failure| failure_kind(&failure))?;
        let ended_here = ended.is_some_and(|run| run.ended_here);
        if let Some(retire) = retire.filter(|_| ended_here) {
            retire();
        }
        Ok(ended_here)
    }

    /// The highest counters that the run, its session or its transcript holds, its closed
    /// task's details and its sandbox violations. A transcript that cannot be read raises no
    /// counter, so it never completes a run.
    async fn facts(&self, candidate: &TerminationCandidate) -> anyhow::Result<Facts> {
        let row = self
            .lease
            .pool()
            .get()
            .await?
            .query_one(
                "SELECT COALESCE(s.tool_call_count, 0)::bigint AS tools,
                        COALESCE(s.turn_count, 0)::bigint AS turns,
                        r.resume_metadata_json -> 'sandbox' AS sandbox,
                        t.id::text AS task_id, t.seq_num::bigint AS task_seq,
                        t.closed_at, t.closed_commit_sha
                 FROM agent_runs AS r
                 LEFT JOIN sessions AS s ON s.id = r.child_session_id
                 LEFT JOIN tasks AS t ON t.id = r.task_id AND t.closed_at IS NOT NULL
                 WHERE r.id = $1",
                &[&candidate.run_id],
            )
            .await?;
        let mut counters = candidate.counters.map(i64::from);
        let mut raise = |counts: [i64; 2]| {
            for (counter, count) in counters.iter_mut().zip(counts) {
                *counter = (*counter).max(count);
            }
        };
        raise([row.try_get("tools")?, row.try_get("turns")?]);
        if let Some(session) = candidate.child_session_id {
            let config = self.config.borrow().clone();
            match activity_counts(&self.transcripts, Some(&config), session).await {
                Ok(counts) => raise(counts.unwrap_or_default()),
                Err(_) => tracing::warn!(
                    target: TARGET,
                    run_id = %candidate.run_id,
                    "a termination's transcript could not be counted"
                ),
            }
        }
        let close_details = match (
            row.try_get::<_, Option<&str>>("task_id")?,
            row.try_get::<_, Option<DateTime<Utc>>>("closed_at")?,
        ) {
            (Some(id), Some(closed_at)) => Some(closed_task_details(&ClosedTask {
                id,
                seq_num: row.try_get("task_seq")?,
                closed_at,
                closed_commit_sha: row.try_get("closed_commit_sha")?,
            })),
            _ => None,
        };
        let sandbox: Option<Value> = row.try_get("sandbox")?;
        let home = self.home.clone();
        let sandbox_violations =
            tokio::task::spawn_blocking(move || ending_violation_count(&home, sandbox.as_ref()))
                .await?;
        Ok(Facts {
            counters: counters.map(|count| i32::try_from(count.max(0)).unwrap_or(i32::MAX)),
            close_details,
            sandbox_violations,
        })
    }

    /// Ends this machine's runs that never initialized and returns how many it ended.
    async fn time_out(&self) -> Result<u64, RunReadError> {
        let timeout = Duration::from_secs(
            positive_setting(&self.config.borrow(), INIT_TIMEOUT_KEY)
                .unwrap_or(INIT_TIMEOUT_DEFAULT),
        );
        let runs = uninitialized_runs(self.lease.pool(), self.machine_id, timeout)
            .await
            .map_err(RunReadError::Transaction)?;
        let held = self.held(runs.is_empty()).await?;
        let mut ended = 0;
        for run in &runs {
            if FenceCapture::current_refused() {
                break;
            }
            match self.end_uninitialized(run, timeout, &held).await {
                Ok(true) => {
                    ended += 1;
                    self.cleanup.clean_run(run.id, true).await;
                }
                Ok(false) => {}
                Err(failure) => tracing::warn!(
                    target: TARGET,
                    run_id = %run.id,
                    kind = failure_kind(&failure),
                    "a run that never initialized could not be ended"
                ),
            }
        }
        Ok(ended)
    }

    /// Ends one run that never initialized, and returns whether it did. A run whose own
    /// process still runs is not ended: without a terminal it gets the fail intent the
    /// unhealthy-run sweep carries out, and with an exited one it is left as it is.
    async fn end_uninitialized(
        &self,
        run: &UninitializedRun,
        timeout: Duration,
        held: &[Uuid],
    ) -> Result<bool, StopFailure> {
        let pool = self.lease.pool();
        let sessions = self.host.sessions.clone();
        let retire = self
            .host
            .ports
            .prepare_session_retirement(run.child_session);
        let ended_here = match run.exit {
            InitExit::Terminal(terminal_id) => {
                let terminal = self.host.ports.terminal(run.id, terminal_id);
                stop_uninitialized_run(
                    pool,
                    terminal.as_ref(),
                    sessions,
                    self.machine_id,
                    timeout,
                    run,
                    held,
                )
                .await?
                .is_some_and(|ended| ended.ended_here)
            }
            InitExit::Process { pid, terminal } => {
                let identity = SystemProcesses.inspect(&AgentProcess {
                    pid,
                    provider: &run.provider,
                    session: Some(run.child_session),
                });
                match (identity, terminal) {
                    (ProcessIdentity::Matched { .. }, None) => {
                        record_uninitialized_process(pool, self.machine_id, timeout, run)
                            .await
                            .map_err(StopFailure::Storage)?;
                        false
                    }
                    (ProcessIdentity::Mismatched | ProcessIdentity::Exited, Some(_)) => {
                        self.fail(run, timeout, held).await?
                    }
                    _ => {
                        tracing::warn!(
                            target: TARGET,
                            run_id = %run.id,
                            "a run that never initialized is left: its process still runs or \
                             nothing proves that it is gone"
                        );
                        false
                    }
                }
            }
            InitExit::Neither => self.fail(run, timeout, held).await?,
        };
        if let Some(retire) = retire.filter(|_| ended_here) {
            retire();
        }
        Ok(ended_here)
    }

    async fn fail(
        &self,
        run: &UninitializedRun,
        timeout: Duration,
        held: &[Uuid],
    ) -> Result<bool, StopFailure> {
        fail_uninitialized_run(
            self.lease.pool(),
            self.host.sessions.clone(),
            self.machine_id,
            timeout,
            run,
            held,
        )
        .await
        .map_err(StopFailure::Storage)
    }

    /// The terminals of this machine's active runs whose spawn is still in doubt. It is read
    /// after the runs are selected, so that it covers every terminal they are bound to. A pass
    /// with no runs to end asks nothing.
    async fn held(&self, idle: bool) -> Result<Vec<Uuid>, RunReadError> {
        if idle {
            return Ok(Vec::new());
        }
        let terminals = active_terminals(self.lease.pool(), self.machine_id).await?;
        Ok(held_terminals(self.owners.as_ref(), &terminals).await)
    }
}
