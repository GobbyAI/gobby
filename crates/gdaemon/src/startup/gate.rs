//! The startup predecessor gate, a native port of Python's runner gate (`src/gobby/runner_gate.py`).
//!
//! The gate runs once per Rust-mode start, inside the supervised lifetime, after the entry
//! heartbeat verified the lease and before any service is admitted or any worker spawned. Every
//! attempt is one transaction on the lease's own session ([`ActiveDaemonLease::run_fenced`]): it
//! terminates the backends it sees named under this deployment's hub prefix, takes the terminal
//! fence's transaction advisory lock exclusively, then terminates every such backend until none
//! is left. The session that holds the lease runs every statement, so a lost lease session ends
//! the gate's statements with it, and a contender can take the lease only once the old gate can
//! no longer terminate anything.
//!
//! Every predecessor write runs in a guarded transaction that holds the fence shared to its end
//! ([`gobby_core::write_fence`]). The termination before the exclusive wait ends the hub-named
//! holders the attempt can see, so they cannot hold the wait to its lock timeout. A holder that
//! arrives after that scan, or one outside the prefix (a native daemon's pool), holds the
//! exclusive wait until it ends: past the gate's budget the gate fails and admits nothing.

use std::sync::Arc;
use std::time::Duration;

use deadpool_postgres::Transaction;
use deadpool_postgres::tokio_postgres::{self, error::SqlState};
use futures_util::future::BoxFuture;
use gobby_core::deployment::{hub_application_prefix, terminal_fence_key};
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, timeout};

use crate::lease::{ActiveDaemonLease, FencedError};

/// The whole gate's budget (Python's `GATE_DEADLINE_SECONDS`).
pub const GATE_DEADLINE: Duration = Duration::from_secs(60);
/// One attempt's statement bound (`GATE_STATEMENT_TIMEOUT_MS`).
const STATEMENT_TIMEOUT: Duration = Duration::from_millis(6_000);
/// One attempt's wait for the fence (`GATE_LOCK_TIMEOUT_MS`).
const LOCK_TIMEOUT: Duration = Duration::from_millis(5_000);
/// The bound of the diagnostic read once the fence was never taken
/// (`GATE_DIAGNOSTIC_TIMEOUT_MS`).
const DIAGNOSTIC_TIMEOUT: Duration = Duration::from_millis(2_000);
/// How long one `pg_terminate_backend` waits for its backend to exit, in milliseconds
/// (`GATE_TERMINATE_TIMEOUT_MS`).
const TERMINATE_TIMEOUT_MS: i64 = 1_000;
/// The pause after a fence wait that reached its lock timeout (`GATE_RETRY_BACKOFF_SECONDS`).
const RETRY_BACKOFF: Duration = Duration::from_millis(100);
/// The pause between termination passes (`runner_gate.py:108`).
const SEVER_POLL: Duration = Duration::from_millis(50);
/// The least budget an attempt starts with: Python's connect timeout plus its statement
/// timeout (`runner_gate.py:155`).
const MINIMUM_ATTEMPT_BUDGET: Duration = Duration::from_secs(11);
/// The grace past the deadline before the gate is abandoned (`GATE_WATCHDOG_GRACE_SECONDS`).
const WATCHDOG_GRACE: Duration = Duration::from_secs(1);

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
        if self.token.is_empty() {
            return Err(GateError::Failed(
                "Gate request requires deployment_token".to_owned(),
            ));
        }
        if self.exclude_family == Some("") {
            return Err(GateError::Failed(
                "Gate request requires a nonempty successor_application_name".to_owned(),
            ));
        }
        let representable = Instant::now()
            .checked_add(self.deadline.saturating_add(WATCHDOG_GRACE))
            .is_some();
        if self.deadline.is_zero() || !representable {
            return Err(GateError::Failed(
                "Gate request requires a positive, finite deadline".to_owned(),
            ));
        }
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

/// Where a test's pause holds the gate's first attempt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PausePoint {
    /// At the attempt's start, before anything is terminated.
    Start,
    /// Right before the attempt's exclusive wait for the fence.
    BeforeLock,
    /// Once the fence is held, before the termination loop.
    #[default]
    Severing,
}

/// A test's pause in the gate, at its [`PausePoint`].
#[derive(Default)]
pub struct GatePause {
    reached: Notify,
    resume: Notify,
    at: PausePoint,
}

impl GatePause {
    /// A pause at `point`.
    pub fn at(point: PausePoint) -> Self {
        Self {
            at: point,
            ..Self::default()
        }
    }

    /// Holds the gate here once, if this is the pause's point.
    async fn hold(pause: &mut Option<Arc<Self>>, point: PausePoint) {
        if let Some(held) = pause.take_if(|pause| pause.at == point) {
            held.reached.notify_one();
            held.resume.notified().await;
        }
    }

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
    lease: &mut ActiveDaemonLease,
    request: GateRequest<'_>,
    pause: Option<Arc<GatePause>>,
) -> Result<(), GateError> {
    request.validate()?;
    let budget = request.deadline;
    match timeout(budget + WATCHDOG_GRACE, attempts(lease, request, pause)).await {
        Ok(outcome) => outcome,
        // The dropped attempt published the loss and closed the lease session with its
        // transaction, so nothing more is terminated.
        Err(_) => Err(GateError::Failed(format!(
            "Predecessor gate watchdog expired after {}s",
            budget.as_secs_f64()
        ))),
    }
}

/// The retry loop: one fenced attempt while an attempt's budget remains, then the diagnostic.
async fn attempts(
    lease: &mut ActiveDaemonLease,
    request: GateRequest<'_>,
    pause: Option<Arc<GatePause>>,
) -> Result<(), GateError> {
    let deadline = Instant::now() + request.deadline;
    let scope = Scope {
        key: terminal_fence_key(request.token),
        pattern: format!("{}%", hub_application_prefix(request.token)),
        exclude: request.exclude_family.map(str::to_owned),
    };
    let mut last_lock_error: Option<String> = None;
    while deadline.saturating_duration_since(Instant::now()) >= MINIMUM_ATTEMPT_BUDGET {
        let attempt = scope.clone();
        let paused = pause.clone();
        let outcome = lease
            .run_fenced(
                STATEMENT_TIMEOUT,
                LOCK_TIMEOUT,
                move |transaction, _fence| Box::pin(attempt.run(transaction, deadline, paused)),
            )
            .await;
        match outcome {
            Ok(()) => return Ok(()),
            Err(FencedError::Lost(error)) => {
                return Err(GateError::LeaseLost(crate::lease::failure_class(&error)));
            }
            Err(FencedError::Inner(AttemptError::LockNotAvailable(error))) => {
                last_lock_error = Some(error);
                sleep(RETRY_BACKOFF).await;
            }
            Err(FencedError::Inner(AttemptError::Failed(error))) => {
                return Err(GateError::Failed(error));
            }
        }
    }
    let detail = diagnose(lease, &scope).await?;
    let suffix = last_lock_error
        .map(|error| format!("; last_lock_error=LockNotAvailable: {error}"))
        .unwrap_or_default();
    Err(GateError::Failed(format!(
        "Predecessor fence deadline expired ({detail}){suffix}"
    )))
}

/// What one attempt fences and severs.
#[derive(Clone)]
struct Scope {
    key: i64,
    /// `gobby-hub-{token}-%`.
    pattern: String,
    exclude: Option<String>,
}

/// Why one attempt ended without severing every predecessor.
enum AttemptError {
    /// The fence wait reached its lock timeout (SQLSTATE 55P03); the loop retries.
    LockNotAvailable(String),
    /// Anything else; the gate fails.
    Failed(String),
}

impl From<tokio_postgres::Error> for AttemptError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Failed(gobby_core::postgres::driver_error_class(&error))
    }
}

impl Scope {
    /// One attempt inside the lease session's transaction (`runner_gate.py:166-182`).
    async fn run(
        self,
        transaction: &Transaction<'_>,
        deadline: Instant,
        mut pause: Option<Arc<GatePause>>,
    ) -> Result<(), AttemptError> {
        GatePause::hold(&mut pause, PausePoint::Start).await;
        // A hub-named predecessor holding the fence shared would hold the exclusive wait below
        // to its lock timeout; the ones this scan sees end first.
        self.terminate_visible(transaction).await?;
        GatePause::hold(&mut pause, PausePoint::BeforeLock).await;
        if let Err(error) = transaction
            .query_one("SELECT pg_advisory_xact_lock($1)", &[&self.key])
            .await
        {
            return Err(if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) {
                AttemptError::LockNotAvailable(gobby_core::postgres::driver_error_class(&error))
            } else {
                error.into()
            });
        }
        GatePause::hold(&mut pause, PausePoint::Severing).await;
        loop {
            // pg_stat_activity is a per-transaction snapshot; it must be cleared to observe a
            // terminated backend's exit (runner_gate.py:87-91).
            transaction
                .execute("SELECT pg_stat_clear_snapshot()", &[])
                .await?;
            let pids = self.predecessors(transaction).await?;
            if pids.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(AttemptError::Failed(format!(
                    "Predecessor backends remained alive after termination: {pids:?}"
                )));
            }
            Self::terminate(transaction, &pids).await?;
            sleep(SEVER_POLL).await;
        }
    }

    /// One pass over the predecessors visible now, before the exclusive wait.
    async fn terminate_visible(&self, transaction: &Transaction<'_>) -> Result<(), AttemptError> {
        transaction
            .execute("SELECT pg_stat_clear_snapshot()", &[])
            .await?;
        let pids = self.predecessors(transaction).await?;
        Self::terminate(transaction, &pids).await
    }

    /// Terminates each of `pids`, waiting up to [`TERMINATE_TIMEOUT_MS`] for each to exit.
    async fn terminate(transaction: &Transaction<'_>, pids: &[i32]) -> Result<(), AttemptError> {
        for pid in pids {
            transaction
                .query_one(
                    "SELECT pg_terminate_backend($1, $2)",
                    &[pid, &TERMINATE_TIMEOUT_MS],
                )
                .await?;
        }
        Ok(())
    }

    /// Every other backend of this database named under the hub prefix and outside the excluded
    /// family, by pid (`runner_gate.py:47-75`).
    async fn predecessors(&self, transaction: &Transaction<'_>) -> Result<Vec<i32>, AttemptError> {
        let rows = match &self.exclude {
            None => {
                transaction
                    .query(
                        "SELECT pid FROM pg_stat_activity \
                         WHERE datname = current_database() AND pid <> pg_backend_pid() \
                         AND application_name LIKE $1 ORDER BY pid",
                        &[&self.pattern],
                    )
                    .await?
            }
            Some(family) => {
                let derived = format!("{family}-%");
                transaction
                    .query(
                        "SELECT pid FROM pg_stat_activity \
                         WHERE datname = current_database() AND pid <> pg_backend_pid() \
                         AND application_name LIKE $1 AND application_name <> $2 \
                         AND application_name NOT LIKE $3 ORDER BY pid",
                        &[&self.pattern, family, &derived],
                    )
                    .await?
            }
        };
        Ok(rows
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?)
    }

    /// The holders of this deployment's fence, transaction or session lock alike.
    async fn fence_holders(&self, transaction: &Transaction<'_>) -> Result<Vec<i32>, AttemptError> {
        let rows = transaction
            .query(
                "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted \
                 AND objsubid = 1 AND database = (SELECT oid FROM pg_database \
                 WHERE datname = current_database()) \
                 AND ((classid::bigint << 32) | objid::bigint) = $1 ORDER BY pid",
                &[&self.key],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?)
    }
}

/// The bounded diagnostic once the fence was never taken (`runner_gate.py:111-129`): the
/// predecessors and the fence's holders. A lost lease session is still a lost lease.
async fn diagnose(lease: &mut ActiveDaemonLease, scope: &Scope) -> Result<String, GateError> {
    let read = scope.clone();
    let outcome = lease
        .run_fenced(
            DIAGNOSTIC_TIMEOUT,
            DIAGNOSTIC_TIMEOUT,
            move |transaction, _fence| {
                Box::pin(async move {
                    let pids = read.predecessors(transaction).await?;
                    let holders = read.fence_holders(transaction).await?;
                    Ok((pids, holders))
                })
            },
        )
        .await;
    let key = scope.key;
    match outcome {
        Ok((pids, holders)) => Ok(format!(
            "fence_key={key}, predecessor_pids={pids:?}, fence_holders={holders:?}"
        )),
        Err(FencedError::Lost(error)) => {
            Err(GateError::LeaseLost(crate::lease::failure_class(&error)))
        }
        Err(FencedError::Inner(
            AttemptError::Failed(error) | AttemptError::LockNotAvailable(error),
        )) => Ok(format!("fence_key={key}, diagnostic_error={error}")),
    }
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

#[cfg(test)]
#[path = "gate/fence_tests.rs"]
mod fence_tests;
