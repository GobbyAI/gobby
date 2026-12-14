//! The owned session expiry steps as native steps of the hourly expiry pass. Nothing binds
//! them yet, so Python stays their only owner.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::expiry::{HandoffCandidate, ReleasedTerminals};
use gobby_sessions::jobs::{ExpirySettings, ExpiryStep, run_expiry_step};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::session_links::{HandoffTerminal, released_handoff_sessions};
use tokio::sync::watch;
use uuid::Uuid;

use crate::periodic::natives::NativeContext;
use crate::periodic::{NativeFuture, NativeOutcome, NativeStep, NativeStop, SegmentSpec};

/// Each owned step with its segment, in the order the pass runs them. They share one pool
/// under the lease's write fence, so a replaced lease commits nothing.
pub fn expiry_steps(
    context: &NativeContext<'_>,
    config: &watch::Receiver<ConfigEpoch>,
    sink: &StatusSink,
) -> io::Result<Vec<(SegmentSpec, Arc<dyn NativeStep>)>> {
    let pool = crate::native_pools::build_set(context.database_url, false, context.fence)
        .map_err(io::Error::other)?
        .active;
    if context.fence.is_none() {
        pool.revoke_fence();
    }
    let pass = Arc::new(Pass {
        pool,
        config: config.clone(),
        home: context.home.to_owned(),
        sink: Arc::clone(sink),
    });
    Ok(ExpiryStep::ALL
        .into_iter()
        .map(|step| {
            let segment = SegmentSpec::Native {
                step: step.name().to_owned(),
                skip_rest_on_error: true,
                error_scope: "expire-pass".to_owned(),
            };
            let native = Expiry {
                pass: Arc::clone(&pass),
                step,
            };
            (segment, Arc::new(native) as Arc<dyn NativeStep>)
        })
        .collect())
}

struct Pass {
    pool: Pool,
    config: watch::Receiver<ConfigEpoch>,
    home: PathBuf,
    sink: StatusSink,
}

impl Pass {
    /// The current revision's thresholds. An unset key means Python's default.
    fn settings(&self) -> ExpirySettings {
        let values = Arc::clone(&self.config.borrow().active_values);
        let number = |key: &str, default: f64| {
            values
                .get(key)
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(default)
        };
        ExpirySettings {
            idle_minutes: number("session_lifecycle.active_session_pause_minutes", 30.0),
            stale_hours: number("session_lifecycle.stale_session_timeout_hours", 24.0),
            machine_id: read_machine_id_from_home(&self.home)
                .ok()
                .and_then(|machine| Uuid::parse_str(&machine).ok()),
        }
    }
}

struct Expiry {
    pass: Arc<Pass>,
    step: ExpiryStep,
}

impl NativeStep for Expiry {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let (pass, step) = (Arc::clone(&self.pass), self.step);
        Box::pin(async move {
            let settings = pass.settings();
            let outcome = pass
                .pool
                .transaction(None, async |tx| -> Result<u64, TransactionError> {
                    run_expiry_step(tx, step, &settings, &TerminalsTable, &pass.sink).await
                })
                .await;
            NativeOutcome {
                ok: outcome.is_ok(),
                error: outcome.err().map(|error| error.to_string()),
                next_delay: None,
                count: None,
            }
        })
    }
}

/// The terminal family's own read.
struct TerminalsTable;

impl ReleasedTerminals for TerminalsTable {
    fn released_handoff_sessions<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        candidates: &'a [HandoffCandidate],
    ) -> BoxFut<'a, Result<Vec<Uuid>, TransactionError>> {
        Box::pin(async move {
            let candidates: Vec<_> = candidates
                .iter()
                .map(|candidate| HandoffTerminal {
                    session_id: candidate.session_id,
                    terminal_id: candidate.terminal_id.clone(),
                    project_id: candidate.project_id,
                    machine_id: candidate.machine_id,
                })
                .collect();
            released_handoff_sessions(tx, &candidates).await
        })
    }
}
