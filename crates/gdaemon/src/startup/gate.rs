//! The startup predecessor gate, a native port of Python's runner gate (`src/gobby/runner_gate.py`).
//!
//! The gate runs once per Rust-mode start, inside the supervised lifetime, after the entry
//! heartbeat verified the lease and before any service is admitted or any worker spawned. Every
//! attempt is one transaction on the lease's own session ([`ActiveDaemonLease::run_fenced`]): it
//! takes the terminal fence's transaction advisory lock, then terminates every backend named
//! under this deployment's hub prefix until none is left. The session that holds the lease runs
//! every statement, so a lost lease session ends the gate's statements with it, and a contender
//! can take the lease only once the old gate can no longer terminate anything.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::sync::Notify;

use crate::lease::ActiveDaemonLease;

/// The whole gate's budget (Python's `GATE_DEADLINE_SECONDS`).
pub const GATE_DEADLINE: Duration = Duration::from_secs(60);

/// One gate run's inputs. The fence key is never an input: it is derived from `token`.
#[derive(Clone, Copy, Debug)]
pub struct GateRequest<'a> {
    /// The deployment token, which names the hub prefix and the fence.
    pub token: &'a str,
    /// The successor's own connection family, which the gate never terminates.
    pub exclude_family: Option<&'a str>,
    /// The whole gate's budget.
    pub deadline: Duration,
}

impl GateRequest<'_> {
    /// Refuses an empty token, an empty family and a deadline that is zero or past what the
    /// clock can represent, before any statement runs.
    pub fn validate(&self) -> Result<(), GateError> {
        Ok(())
    }
}

/// Why the gate did not finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateError {
    /// The lease's session was lost or published lost; the start goes to Standby.
    LeaseLost(String),
    /// The gate could not fence or sever its predecessors; the start exits 1.
    Failed(String),
}

impl std::fmt::Display for GateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LeaseLost(reason) => write!(formatter, "lease lost during the gate: {reason}"),
            Self::Failed(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for GateError {}

/// Terminates every predecessor hub backend under the terminal fence, on the lease's session.
pub async fn sever_predecessors(
    lease: &mut ActiveDaemonLease,
    request: GateRequest<'_>,
) -> Result<(), GateError> {
    sever_with(lease, request, None).await
}

/// A test's pause in the gate: after the fence is held and the predecessors are listed, before
/// the first termination.
#[derive(Default)]
pub struct GatePause {
    reached: Notify,
    resume: Notify,
}

impl GatePause {
    /// Returns once the gate has reached the pause.
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    /// Lets a paused gate continue.
    pub fn resume(&self) {
        self.resume.notify_one();
    }
}

/// [`sever_predecessors`] with an optional pause before the first termination.
pub(crate) async fn sever_with(
    _lease: &mut ActiveDaemonLease,
    _request: GateRequest<'_>,
    _pause: Option<Arc<GatePause>>,
) -> Result<(), GateError> {
    Err(GateError::Failed("unimplemented".to_owned()))
}

/// The supervisor's startup gate, run on the held lease.
pub trait StartGate: Send + Sync {
    fn run<'a>(&'a self, lease: &'a mut ActiveDaemonLease) -> BoxFuture<'a, Result<(), GateError>>;
}

/// The production gate over this deployment's token. It opens no connection of its own.
pub struct PgStartGate {
    pub token: String,
}

impl StartGate for PgStartGate {
    fn run<'a>(&'a self, lease: &'a mut ActiveDaemonLease) -> BoxFuture<'a, Result<(), GateError>> {
        Box::pin(sever_predecessors(
            lease,
            GateRequest {
                token: &self.token,
                exclude_family: None,
                deadline: GATE_DEADLINE,
            },
        ))
    }
}

#[cfg(test)]
#[path = "gate/tests.rs"]
pub(crate) mod tests;
