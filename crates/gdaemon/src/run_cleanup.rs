//! What follows after the unhealthy-run sweep has ended a run: the rest of
//! `post_terminal_cleanup` in `src/gobby/agents/terminal_cleanup.py` (#27538), and the
//! startup reap of runners without an active run
//! (`_reap_orphaned_srt_runners_on_startup` in `src/gobby/runner_lifecycle_agents.py`).
//!
//! Each step is attempted once. A failure is logged by its run id only, and the next step
//! still runs. No log line carries a pid, an argument, the environment or an error's text.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use gobby_agents::attention::{AttentionStore, AttentionTransition};
use gobby_agents::node_cancel::Reach;
use gobby_agents::run_process::Processes;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff};
use gobby_agents::runs::relaunch::RelaunchError;
use gobby_agents::termination_execution::{Execution, KillMode, Stopped, kill_run};
use gobby_agents::termination_requests::AdmittedKill;
use gobby_agents::unhealthy::SweepPass;
use gobby_core::family::Extensions;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::recovery_step::RecoveryRegistry;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use crate::front_door::hook_execution::lanes::LaneHandles;
use crate::hook_session_end::{
    OwnerSessionEndReleases, SessionEndScope, release_in_order, terminated_releases,
};
use crate::nodes::agents::sandbox::reaper::SandboxReaper;
use crate::nodes::agents::sandbox::runner_reap::{
    RunnerWaits, discover_runners, reap_orphaned_runner_trees,
};

mod parked;
pub(crate) mod startup;

/// The daemon's cleanup of the runs a sweep pass ended. The daemon inserts one as a family
/// extension.
pub(crate) struct RunCleanup {
    pool: Arc<Pool>,
    attention: Arc<AttentionStore>,
    delivery: Arc<dyn CompletionDelivery>,
    home: PathBuf,
    sandbox: SandboxReaper,
    /// This daemon's start. What is younger belongs to it and is no leftover.
    boot: SystemTime,
    orphans_reaped: AtomicBool,
}

/// An ended run, as its own committed row names it.
struct EndedRun {
    status: String,
    parked: bool,
    /// The child session and the scope of its releases.
    session: Option<(Uuid, SessionEndScope)>,
}

impl RunCleanup {
    pub(crate) fn new(
        pool: Arc<Pool>,
        attention: Arc<AttentionStore>,
        delivery: Arc<dyn CompletionDelivery>,
        home: PathBuf,
        boot: SystemTime,
    ) -> Self {
        let environment: BTreeMap<String, String> = std::env::vars().collect();
        Self {
            pool,
            attention,
            delivery,
            sandbox: SandboxReaper::new(home.clone(), &environment),
            home,
            boot,
            orphans_reaped: AtomicBool::new(false),
        }
    }

    /// The delivery that ended runs are handed to.
    pub(crate) fn delivery(&self) -> &dyn CompletionDelivery {
        self.delivery.as_ref()
    }

    /// Cleans up after every run `pass` ended. A run in `pass.completed` was handed off and
    /// released by the owner that settled it, so it loses only its attention entry.
    pub(crate) async fn clean(&self, pass: &SweepPass) {
        for &run_id in &pass.ended {
            if pass.completed.contains(&run_id) {
                self.clear_attention(run_id).await;
            } else {
                self.clean_run(run_id, true).await;
            }
        }
    }

    /// Cleans up after one ended run, in Python's order: the hand-off, the attention entry,
    /// then the releases. Without `hand_off` whoever ended the run has handed it off already.
    /// A parked run resumes with what it holds, so it loses only its attention entry.
    pub(crate) async fn clean_run(&self, run_id: Uuid, hand_off: bool) {
        let ended = match self.ended_run(run_id).await {
            Ok(run) => run.filter(|run| !run.parked),
            Err(_) => {
                tracing::warn!(%run_id, "an ended run could not be read for its cleanup");
                None
            }
        };
        if let Some(run) = ended.as_ref().filter(|_| hand_off) {
            self.hand_off(run_id, &run.status).await;
        }
        self.clear_attention(run_id).await;
        if let Some((session_id, scope)) = ended.and_then(|run| run.session) {
            let releases = OwnerSessionEndReleases::for_run(
                &self.pool,
                scope,
                run_id,
                session_id,
                &self.sandbox,
            );
            release_in_order(&releases, &terminated_releases(run_id, session_id)).await;
        }
    }

    /// Reaps the runners a daemon crash left behind, once per daemon. An attempt that failed
    /// is repeated by the next pass.
    pub(crate) async fn reap_orphans(&self, machine_id: Uuid) {
        if self.orphans_reaped.load(Ordering::Acquire) {
            return;
        }
        match self.reap_orphans_once(machine_id).await {
            Ok(()) => self.orphans_reaped.store(true, Ordering::Release),
            Err(_) => tracing::warn!("the runners without an active run could not be reaped"),
        }
    }

    /// Discovers the runners before it reads the active runs, so a run that starts in between
    /// keeps its runner. A runner younger than this daemon is its own and stays. A failed read,
    /// or a lost lease, reaps nothing.
    ///
    /// The transaction of that read holds the deployment fence until the reap has ended, so a
    /// successor cannot take over between them. Its own task owns it: a cancelled caller ends
    /// neither. The reap waits at most [`RunnerWaits::default`], 4 seconds in all, which is
    /// less than one wait of the successor's gate for the fence.
    async fn reap_orphans_once(&self, machine_id: Uuid) -> anyhow::Result<()> {
        let home = self.home.clone();
        let runners = tokio::task::spawn_blocking(move || discover_runners(&home))
            .await?
            .started_before(self.boot);
        let pool = Arc::clone(&self.pool);
        tokio::spawn(FenceCapture::carry(async move {
            pool.fenced_transaction(None, async |tx| {
                let rows = tx
                    .query(
                        "SELECT id FROM agent_runs
                         WHERE status IN ('queued', 'pending', 'running')
                           AND machine_id = $1",
                        &[&machine_id],
                    )
                    .await?;
                let active = rows
                    .iter()
                    .map(|row| row.try_get(0))
                    .collect::<Result<BTreeSet<Uuid>, _>>()?;
                tokio::task::spawn_blocking(move || {
                    reap_orphaned_runner_trees(runners, &active, RunnerWaits::default())
                })
                .await?;
                anyhow::Ok(())
            })
            .await
        }))
        .await?
    }

    /// The committed row of `run_id`, or `None` while the run has not ended.
    async fn ended_run(&self, run_id: Uuid) -> anyhow::Result<Option<EndedRun>> {
        self.pool
            .fenced_transaction(None, async |tx| {
                let Some(row) = tx
                    .query_opt(
                        "SELECT r.status, r.terminal_reason IS NOT DISTINCT FROM 'daemon_stop',
                                r.machine_id, c.id, c.project_id
                         FROM agent_runs r
                         LEFT JOIN sessions c ON c.id = r.child_session_id
                         WHERE r.id = $1
                           AND r.status IN ('success', 'error', 'timeout', 'cancelled')",
                        &[&run_id],
                    )
                    .await?
                else {
                    return Ok(None);
                };
                let session = match row.try_get::<_, Option<Uuid>>(3)? {
                    Some(session_id) => Some((
                        session_id,
                        SessionEndScope {
                            machine_id: row.try_get(2)?,
                            project_id: row.try_get(4)?,
                        },
                    )),
                    None => None,
                };
                Ok::<_, anyhow::Error>(Some(EndedRun {
                    status: row.try_get(0)?,
                    parked: row.try_get(1)?,
                    session,
                }))
            })
            .await
    }

    /// Tells the run's waiters and has its credentials revoked. The run has ended, so a
    /// refusal while the daemon stops changes nothing here: the startup reconciliation
    /// revokes them later (`completion_delivery.rs`).
    async fn hand_off(&self, run_id: Uuid, status: &str) {
        let verb = match status {
            "timeout" => "timed out",
            "cancelled" => "cancelled",
            "success" => "completed",
            _ => "failed",
        };
        let _ = self
            .delivery
            .deliver_completion(CompletionHandoff::Existing {
                run_id,
                message: Some(format!("Agent {run_id} {verb}")),
            })
            .await;
    }

    async fn clear_attention(&self, run_id: Uuid) {
        let cleared = self
            .attention
            .transition(AttentionTransition {
                entry_id: &format!("run:{run_id}"),
                ..AttentionTransition::default()
            })
            .await;
        if cleared.is_err() {
            tracing::warn!(%run_id, "an ended run's attention entry could not be cleared");
        }
    }
}

/// Inserts the [`RunCleanup`] over the installed [`LaneHandles`] and serve's completion
/// delivery, and registers its startup step for `machine_id`. Without either nothing is
/// inserted, and the sweep's step refuses to build.
///
/// Serve calls this before any listener is bound, so no chat or agent of this daemon is older
/// than the boot time taken here.
pub(crate) fn install(extensions: &mut Extensions, machine_id: Uuid) {
    install_since(extensions, SystemTime::now());
    let (Some(cleanup), Some(registry)) = (
        extensions.get::<RunCleanup>(),
        extensions.get::<RecoveryRegistry>(),
    ) else {
        return;
    };
    let reaping = Arc::new(startup::SandboxReaping::new(cleanup, machine_id));
    if let Err(error) = startup::register(&registry, reaping) {
        tracing::warn!(?error, "the sandbox reaping step was refused");
    }
}

/// [`install`]'s insertion for a daemon that started at `boot`. The time is taken in the
/// running image, because a re-exec keeps the process's own start time.
pub(crate) fn install_since(extensions: &mut Extensions, boot: SystemTime) {
    let Some(handles) = extensions.get::<LaneHandles>() else {
        tracing::warn!("the ended runs' cleanup stays unbound: no lane handles");
        return;
    };
    let Some(delivery) = extensions.get::<Arc<dyn CompletionDelivery>>() else {
        tracing::warn!("the ended runs' cleanup stays unbound: no completion delivery");
        return;
    };
    let cleanup = RunCleanup::new(
        Arc::clone(&handles.pool),
        Arc::clone(&handles.attention),
        Arc::clone(&*delivery),
        handles.home.clone(),
        boot,
    );
    extensions.insert(cleanup);
}
