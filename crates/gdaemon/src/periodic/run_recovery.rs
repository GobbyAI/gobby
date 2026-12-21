//! The agent-monitor group's native `terminal-run-sessions` step: run recovery
//! ([`gobby_agents::run_recovery`]) on this machine's ended runs.
//!
//! Dormant: its cut stays inactive and its constructor refuses until the daemon has a production
//! host terminal to ask and stop.

use std::io;
use std::sync::Arc;

use gobby_agents::run_recovery::{HOST_BUDGET, Pass, RecoveryPorts, RunRecovery};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use tokio::sync::Mutex;
use uuid::Uuid;

use super::natives::NativeContext;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop};

/// The loop-list step this replaces.
pub const RUN_RECOVERY_STEP: &str = "terminal-run-sessions";

/// The step's own error scope, which no Python step of the group shares, so an earlier step's
/// failure does not skip it and its own failure skips nothing after it.
pub const RUN_RECOVERY_SCOPE: &str = "terminal-run-sessions";

/// One machine's run recovery, its state kept across passes.
pub struct RunRecoveryStep {
    pool: Arc<Pool>,
    sessions: StatusSink,
    machine_id: Uuid,
    ports: Arc<dyn RecoveryPorts>,
    state: Arc<Mutex<RunRecovery>>,
}

impl RunRecoveryStep {
    pub fn new(
        pool: Arc<Pool>,
        sessions: StatusSink,
        machine_id: Uuid,
        ports: Arc<dyn RecoveryPorts>,
    ) -> Self {
        Self {
            pool,
            sessions,
            machine_id,
            ports,
            state: Arc::default(),
        }
    }
}

impl NativeStep for RunRecoveryStep {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let pool = Arc::clone(&self.pool);
        let sessions = Arc::clone(&self.sessions);
        let ports = Arc::clone(&self.ports);
        let state = Arc::clone(&self.state);
        let machine_id = self.machine_id;
        Box::pin(async move {
            let mut recovery = state.lock().await;
            let outcome = recovery
                .pass(&Pass {
                    pool: &pool,
                    sessions,
                    machine_id,
                    ports: ports.as_ref(),
                    held_terminals: &[],
                    host_budget: HOST_BUDGET,
                })
                .await;
            NativeOutcome {
                ok: outcome.error.is_none(),
                error: outcome.error,
                next_delay: None,
                count: None,
            }
        })
    }
}

/// Never active, whatever mode the agents family is in, until the daemon has a production host
/// terminal. The stale-claim sweep's run-session guard follows this predicate.
pub fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

/// Refuses until the daemon has a production host terminal to ask and stop.
pub fn step(_context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Err(io::Error::other(
        "native run recovery has no host terminal yet",
    ))
}
