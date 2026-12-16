//! Dormant binding for the agent run's session-end termination.

use gobby_agents::release::SandboxRetention;
use gobby_agents::runs::{RunReadError, completion::CompletionDelivery};
use gobby_agents::termination::{
    EndedRunAction, EndedRunOutcome, EndedSessionRun, SandboxViolations,
    terminate_ended_session_run,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::{
    handlers::session_end::SessionEndStatus, sessions::managed::AdmittedSessionEndRun,
};
use gobby_sessions::{mutate::StatusSink, processor::Processor};
use uuid::Uuid;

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

/// Required SES-3B port for the live SessionEnd status branch.
pub trait ScopedSessionEndStatus: Send + Sync {
    fn write(
        &self,
        scope: SessionEndScope,
        session_id: Uuid,
        status: SessionEndStatus,
    ) -> BoxFut<'_, anyhow::Result<()>>;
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
pub struct OwnerSessionEndReleases;

impl OwnerSessionEndReleases {
    pub fn new(
        _pool: &Pool,
        _scope: SessionEndScope,
        _admission: &AdmittedSessionEndRun,
        _sandbox: &dyn SessionEndSandboxReaping,
    ) -> Self {
        Self
    }
}

impl SessionEndReleases for OwnerSessionEndReleases {
    fn release(&self, _request: SessionEndRelease) -> BoxFut<'_, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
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
    let worktrees = SessionEndRelease::Worktrees { session_id };
    let sandbox = SessionEndRelease::Sandbox { run_id };
    let terminated = [
        worktrees,
        SessionEndRelease::RunClone { run_id },
        SessionEndRelease::DispatchMutex { run_id },
        SessionEndRelease::SpawnLeaseMarker { run_id },
        SessionEndRelease::StepInstances { session_id },
        sandbox,
    ];
    let already_terminal = [worktrees, sandbox];
    let requests = match outcome {
        EndedRunOutcome::Terminated { .. } => terminated.as_slice(),
        EndedRunOutcome::AlreadyTerminal { .. } => already_terminal.as_slice(),
        EndedRunOutcome::OwnedByTerminator
        | EndedRunOutcome::SessionNotBound
        | EndedRunOutcome::NotFound => return Ok(outcome),
    };
    for &release in requests {
        if let Err(error) = releases.release(release).await {
            tracing::warn!(?release, %error, "SessionEnd resource release failed");
        }
    }
    Ok(outcome)
}
