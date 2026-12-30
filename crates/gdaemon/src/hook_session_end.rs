//! Dormant binding for the agent run's session-end termination.

use gobby_agents::release::{
    SandboxRetention, clear_spawn_lease, record_sandbox_retention, release_clone,
    release_session_worktrees,
};
use gobby_agents::runs::{RunReadError, completion::CompletionDelivery};
use gobby_agents::step_instances::delete_step_instances;
use gobby_agents::termination::{
    EndedRunAction, EndedRunOutcome, EndedSessionRun, RunAttempt, SandboxViolations,
    terminate_ended_session_attempt, terminate_ended_session_run,
};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::route_family::BoxFut;
use gobby_ingress::sessions::{lookup::BoundSession, managed::AdmittedSessionEndRun};
use gobby_sessions::{
    end_status::{EndDisposition, EndStatusOutcome, end_session_status_in},
    hook_rows::HookMutationScope,
    mutate::StatusSink,
    processor::Processor,
    variables::StepInstanceMutation,
};
use gobby_tasks::write::dispatch_mutex::{
    clear_dispatch_mutex_by_run, clear_dispatch_mutex_by_run_in,
};
use gobby_terminals::repository::get_for_update;
use uuid::Uuid;

pub(crate) mod durable;

/// Unregister the admitted session after SessionEnd reaches its handler.
pub fn unregister_session_end_processor(processor: &Processor, admitted_session_id: Uuid) {
    processor.unregister(admitted_session_id);
}

/// Forward the session-end request to its owner. The entry has no production caller yet.
pub async fn terminate_session_end(
    pool: &Pool,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    request: &EndedSessionRun<'_>,
) -> Result<EndedRunOutcome, RunReadError> {
    terminate_ended_session_run(pool, delivery, sessions, request).await
}

/// Termination details prepared by the caller for an admitted SessionEnd.
pub struct SessionEndTermination<'a> {
    pub action: EndedRunAction<'a>,
    pub result: Option<&'a str>,
    pub tool_calls_count: i32,
    pub turns_used: i32,
    pub sandbox_violations: Option<SandboxViolations>,
    pub held_terminals: &'a [Uuid],
}

/// An owner operation selected after an admitted run has settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEndRelease {
    Worktrees {
        session_id: Uuid,
    },
    /// The owner looks up the run's clone and releases it if present.
    RunClone {
        run_id: Uuid,
    },
    DispatchMutex {
        run_id: Uuid,
    },
    SpawnLeaseMarker {
        run_id: Uuid,
    },
    StepInstances {
        session_id: Uuid,
    },
    Sandbox {
        run_id: Uuid,
    },
}

/// Dispatches release requests to the owners of their resources.
pub trait SessionEndReleases: Send + Sync {
    fn release(&self, request: SessionEndRelease) -> BoxFut<'_, anyhow::Result<()>>;
}

/// Machine and project from the same admitted hook as the session and run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionEndScope {
    pub machine_id: Uuid,
    pub project_id: Uuid,
}

/// Write SessionEnd status for the session bound by Ingress.
/// The admitted caller supplies the trusted scope and classified disposition.
pub async fn write_admitted_session_end_status(
    pool: &Pool,
    sink: StatusSink,
    bound: &BoundSession,
    scope: SessionEndScope,
    disposition: EndDisposition,
) -> anyhow::Result<EndStatusOutcome> {
    let row = bound.row();
    let machine_id = row
        .machine_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok());
    if machine_id != Some(scope.machine_id) {
        return Ok(EndStatusOutcome::NotFoundInScope);
    }
    let Ok(session_id) = Uuid::parse_str(&row.id) else {
        return Ok(EndStatusOutcome::NotFoundInScope);
    };
    OwnerScopedSessionEndStatus::new(pool, sink)
        .write(scope, session_id, disposition)
        .await
}

/// Required SES-3B port for the live SessionEnd status branch.
pub trait ScopedSessionEndStatus: Send + Sync {
    fn write(
        &self,
        scope: SessionEndScope,
        session_id: Uuid,
        disposition: EndDisposition,
    ) -> BoxFut<'_, anyhow::Result<EndStatusOutcome>>;
}

/// Dormant Daemon binding for the Sessions end-status owner.
pub struct OwnerScopedSessionEndStatus<'a> {
    pool: &'a Pool,
    sink: StatusSink,
}

impl<'a> OwnerScopedSessionEndStatus<'a> {
    pub fn new(pool: &'a Pool, sink: StatusSink) -> Self {
        Self { pool, sink }
    }
}

impl ScopedSessionEndStatus for OwnerScopedSessionEndStatus<'_> {
    fn write(
        &self,
        scope: SessionEndScope,
        session_id: Uuid,
        disposition: EndDisposition,
    ) -> BoxFut<'_, anyhow::Result<EndStatusOutcome>> {
        let scope = HookMutationScope {
            machine_id: scope.machine_id,
            project_id: scope.project_id,
        };
        Box::pin(async move {
            self.pool
                .fenced_transaction(None, async |tx| {
                    Ok(end_session_status_in(
                        tx,
                        session_id,
                        scope,
                        disposition,
                        std::sync::Arc::clone(&self.sink),
                    )
                    .await?)
                })
                .await
        })
    }
}

/// The admitted, ended run whose Daemon sandbox can be reaped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionEndSandboxRequest {
    pub scope: SessionEndScope,
    pub session_id: Uuid,
    pub run_id: Uuid,
}

pub struct ReapedSessionEndSandbox {
    pub retained: SandboxRetention,
    pub violations: Option<SandboxViolations>,
}

/// Required Daemon port for retention and log counting outside a transaction.
pub trait SessionEndSandboxReaping: Send + Sync {
    fn reap(
        &self,
        request: SessionEndSandboxRequest,
    ) -> BoxFut<'_, anyhow::Result<ReapedSessionEndSandbox>>;
}

/// Dormant composition of the release owners for one admitted SessionEnd.
pub struct OwnerSessionEndReleases<'a> {
    pool: &'a Pool,
    sandbox: &'a dyn SessionEndSandboxReaping,
    request: SessionEndSandboxRequest,
}

struct LockedReleaseRun {
    clone_id: Option<Uuid>,
}

impl<'a> OwnerSessionEndReleases<'a> {
    pub fn new(
        pool: &'a Pool,
        scope: SessionEndScope,
        admission: &AdmittedSessionEndRun,
        sandbox: &'a dyn SessionEndSandboxReaping,
    ) -> Self {
        Self {
            pool,
            sandbox,
            request: SessionEndSandboxRequest {
                scope,
                session_id: admission.session_id(),
                run_id: admission.run_id(),
            },
        }
    }

    /// The release owners for run `run_id` and its child session `session_id`, both read from
    /// the run's own row, under the preconditions of [`terminate_session_end_run`].
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn for_run(
        pool: &'a Pool,
        scope: SessionEndScope,
        run_id: Uuid,
        session_id: Uuid,
        sandbox: &'a dyn SessionEndSandboxReaping,
    ) -> Self {
        Self {
            pool,
            sandbox,
            request: SessionEndSandboxRequest {
                scope,
                session_id,
                run_id,
            },
        }
    }

    async fn lock_admitted_run(
        &self,
        tx: &Transaction<'_>,
    ) -> anyhow::Result<Option<LockedReleaseRun>> {
        durable::guard_run(tx, self.request).await?;
        let SessionEndSandboxRequest {
            scope,
            session_id,
            run_id,
        } = self.request;
        let Some(run) = tx
            .query_opt(
                "SELECT terminal_id, clone_id FROM agent_runs
                 WHERE id = $1 AND machine_id = $2
                   AND (child_session_id IS NULL OR child_session_id = $3)
                   AND status IN ('success', 'error', 'timeout', 'cancelled')
                 FOR UPDATE",
                &[&run_id, &scope.machine_id, &session_id],
            )
            .await?
        else {
            return Ok(None);
        };
        // Match the run, terminal, session order used by termination.
        if let Some(terminal_id) = run.try_get::<_, Option<Uuid>>(0)? {
            get_for_update(tx, terminal_id).await?;
        }
        let bound = tx
            .query_opt(
                "SELECT id FROM sessions
                 WHERE id = $1 AND machine_id = $2 AND project_id = $3 AND agent_run_id = $4
                 FOR UPDATE",
                &[&session_id, &scope.machine_id, &scope.project_id, &run_id],
            )
            .await?
            .is_some();
        if !bound {
            return Ok(None);
        }
        Ok(Some(LockedReleaseRun {
            clone_id: run.try_get(1)?,
        }))
    }

    async fn still_admitted(&self) -> anyhow::Result<bool> {
        self.pool
            .fenced_transaction(None, async |tx| {
                Ok(self.lock_admitted_run(tx).await?.is_some())
            })
            .await
    }

    async fn reap_sandbox(&self) -> anyhow::Result<()> {
        if !self.still_admitted().await? {
            return Ok(());
        }
        let reaped = self.sandbox.reap(self.request).await?;
        self.pool
            .fenced_transaction(None, async |tx| {
                if self.lock_admitted_run(tx).await?.is_some() {
                    record_sandbox_retention(
                        tx,
                        self.request.run_id,
                        &reaped.retained,
                        reaped.violations,
                    )
                    .await?;
                }
                Ok(())
            })
            .await
    }
}

impl SessionEndReleases for OwnerSessionEndReleases<'_> {
    fn release(&self, release: SessionEndRelease) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let SessionEndSandboxRequest {
                scope,
                session_id,
                run_id,
            } = self.request;
            let matches_admission = match release {
                SessionEndRelease::Worktrees {
                    session_id: requested,
                }
                | SessionEndRelease::StepInstances {
                    session_id: requested,
                } => requested == session_id,
                SessionEndRelease::RunClone { run_id: requested }
                | SessionEndRelease::DispatchMutex { run_id: requested }
                | SessionEndRelease::SpawnLeaseMarker { run_id: requested }
                | SessionEndRelease::Sandbox { run_id: requested } => requested == run_id,
            };
            if !matches_admission {
                return Ok(());
            }
            if matches!(release, SessionEndRelease::Sandbox { .. }) {
                return self.reap_sandbox().await;
            }
            if matches!(release, SessionEndRelease::DispatchMutex { .. }) {
                if durable::END_DEBT.try_with(|_| ()).is_ok() {
                    return self
                        .pool
                        .fenced_transaction(None, async |tx| {
                            durable::guard_run(tx, self.request).await?;
                            clear_dispatch_mutex_by_run_in(tx, run_id).await?;
                            Ok(())
                        })
                        .await;
                }
                // The Tasks owner fences the deletion by the exact admitted run.
                if self.still_admitted().await? {
                    clear_dispatch_mutex_by_run(self.pool, run_id).await?;
                }
                return Ok(());
            }
            self.pool
                .fenced_transaction(None, async |tx| {
                    if matches!(release, SessionEndRelease::StepInstances { .. }) {
                        tx.acquire_lock(&StepInstanceMutation::new(session_id))
                            .await?;
                    }
                    let Some(run) = self.lock_admitted_run(tx).await? else {
                        return Ok(());
                    };
                    match release {
                        SessionEndRelease::Worktrees { .. } => {
                            release_session_worktrees(tx, scope.machine_id, run_id, session_id)
                                .await?;
                        }
                        SessionEndRelease::RunClone { .. } => {
                            if let Some(clone_id) = run.clone_id {
                                release_clone(tx, scope.machine_id, run_id, clone_id, session_id)
                                    .await?;
                            }
                        }
                        SessionEndRelease::SpawnLeaseMarker { .. } => {
                            clear_spawn_lease(tx, run_id).await?;
                        }
                        SessionEndRelease::StepInstances { .. } => {
                            delete_step_instances(tx, session_id).await?;
                        }
                        SessionEndRelease::DispatchMutex { .. }
                        | SessionEndRelease::Sandbox { .. } => {}
                    }
                    Ok(())
                })
                .await
        })
    }
}

/// Settle the admitted run and attempt its post-commit releases in order.
pub async fn terminate_admitted_session_end(
    pool: &Pool,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    admission: AdmittedSessionEndRun,
    termination: SessionEndTermination<'_>,
    releases: &dyn SessionEndReleases,
) -> Result<EndedRunOutcome, RunReadError> {
    let run_id = admission.run_id();
    let session_id = admission.session_id();
    let request = EndedSessionRun {
        run_id,
        session_id,
        action: termination.action,
        result: termination.result,
        tool_calls_count: termination.tool_calls_count,
        turns_used: termination.turns_used,
        sandbox_violations: termination.sandbox_violations,
        held_terminals: termination.held_terminals,
    };
    let outcome = terminate_session_end(pool, delivery, sessions, &request).await?;
    let terminated = terminated_releases(run_id, session_id);
    let already_terminal = [
        SessionEndRelease::Worktrees { session_id },
        SessionEndRelease::Sandbox { run_id },
    ];
    let requests = match outcome {
        EndedRunOutcome::Terminated { .. } => terminated.as_slice(),
        EndedRunOutcome::AlreadyTerminal { .. } => already_terminal.as_slice(),
        EndedRunOutcome::OwnedByTerminator
        | EndedRunOutcome::SessionNotBound
        | EndedRunOutcome::NotFound
        | EndedRunOutcome::AttemptChanged => return Ok(outcome),
    };
    release_in_order(releases, requests).await;
    Ok(outcome)
}

/// Every release step of a run this ending settled, in order.
pub(crate) fn terminated_releases(run_id: Uuid, session_id: Uuid) -> [SessionEndRelease; 6] {
    [
        SessionEndRelease::Worktrees { session_id },
        SessionEndRelease::RunClone { run_id },
        SessionEndRelease::DispatchMutex { run_id },
        SessionEndRelease::SpawnLeaseMarker { run_id },
        SessionEndRelease::StepInstances { session_id },
        SessionEndRelease::Sandbox { run_id },
    ]
}

/// Attempt each release in order; a failed step is logged and the next still runs.
pub(crate) async fn release_in_order(
    releases: &dyn SessionEndReleases,
    requests: &[SessionEndRelease],
) {
    for &release in requests {
        if releases.release(release).await.is_err() {
            tracing::warn!(?release, "SessionEnd resource release failed");
        }
    }
}

/// A run that one ending settles with no admission, as its caller read it from the run's own
/// row in one pass. The attempt is never a token: it only names the attempt that was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowEndedRun {
    pub(crate) run_id: Uuid,
    /// The run's child session.
    pub(crate) session_id: Uuid,
    pub(crate) attempt: RunAttempt,
}

/// Settle `run` and attempt its post-commit releases in order, as
/// [`terminate_admitted_session_end`] does for an admitted run. It takes no admission, so its
/// caller owns these preconditions (sec-23402-5140-item3-c, with sec-23402-5140-C3-rows):
///
/// - every field of `run` comes from the run's own row, read in the same pass;
/// - the caller has applied Python's four guards (`_dead_terminal_reason`,
///   `agent_health.py:250-310`) to that row;
/// - `releases` addresses this run and session only.
///
/// The termination re-checks the run under its row lock and settles it only while it is
/// pending or running at `run.attempt` with `run.session_id` bound to it. Any other run is
/// left as it is, with no release step: unlike the admitted end, a run another owner already
/// settled gets none either.
pub(crate) async fn terminate_session_end_run(
    pool: &Pool,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    run: RowEndedRun,
    termination: SessionEndTermination<'_>,
    releases: &dyn SessionEndReleases,
) -> Result<EndedRunOutcome, RunReadError> {
    let RowEndedRun {
        run_id,
        session_id,
        attempt,
    } = run;
    let request = EndedSessionRun {
        run_id,
        session_id,
        action: termination.action,
        result: termination.result,
        tool_calls_count: termination.tool_calls_count,
        turns_used: termination.turns_used,
        sandbox_violations: termination.sandbox_violations,
        held_terminals: termination.held_terminals,
    };
    let outcome =
        terminate_ended_session_attempt(pool, delivery, sessions, &request, attempt).await?;
    if let EndedRunOutcome::Terminated { .. } = outcome {
        release_in_order(releases, &terminated_releases(run_id, session_id)).await;
    }
    Ok(outcome)
}
