use std::sync::Arc;

use serde_json::Value;

use super::registry::WorkerStep;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop, Registry, WorkerPort};
use crate::lifecycle::recovery::driver::{RecoveryDriver, reclassify_fenced_runs};
use crate::lifecycle::worker_exchange::{ExchangeClient, ExchangeError, Request, lend};
use crate::lifecycle::worker_handshake::WorkerChannel;

#[cfg(test)]
mod idle_watchdog;

pub(crate) const GROUP: &str = "agent-monitor";
const STEP: &str = "reconciliation-pending-reclassify";

pub(crate) fn bind(registry: &Registry, recovery: &Arc<RecoveryDriver>) -> anyhow::Result<()> {
    if registry.groups().iter().any(|group| group.group == GROUP) {
        registry
            .bind_worker_native(STEP, Arc::new(Reclassify(Arc::clone(recovery))))
            .map_err(|error| anyhow::anyhow!("cannot bind {STEP}: {error:?}"))?;
    }
    Ok(())
}

struct Reclassify(Arc<RecoveryDriver>);

impl NativeStep for Reclassify {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let recovery = Arc::clone(&self.0);
        Box::pin(async move {
            if !recovery.owns_native_agent_reconciliation() {
                return NativeOutcome {
                    ok: false,
                    error: Some("agent reclassification requires a worker exchange".to_owned()),
                    next_delay: None,
                    count: None,
                };
            }
            match recovery.reclassify_native_fenced_runs().await {
                Ok(count) => NativeOutcome {
                    ok: true,
                    error: None,
                    next_delay: None,
                    count: Some(count),
                },
                Err(_) => NativeOutcome {
                    ok: false,
                    error: Some("native agent reclassification could not finish".to_owned()),
                    next_delay: None,
                    count: None,
                },
            }
        })
    }
}

impl WorkerStep for Reclassify {
    fn run_for_worker(&self, stop: NativeStop, worker: &dyn WorkerPort) -> NativeFuture {
        if self.0.owns_native_agent_reconciliation() {
            self.run(stop)
        } else {
            worker.reclassify_fenced_runs(Arc::clone(&self.0))
        }
    }
}

/// Lend the generation's exchange to scoped recovery. An unsettled classification
/// skips reconciliation and completes the segment successfully.
pub(crate) async fn reclassify<C: WorkerChannel + Send + 'static>(
    client: &ExchangeClient<C>,
    recovery: Arc<RecoveryDriver>,
) -> Result<(), ExchangeError> {
    client
        .try_request(Request::Lend(lend(move |channel, session| {
            Box::pin(async move {
                reclassify_fenced_runs(&recovery, channel, session)
                    .await
                    .map(Value::from)
            })
        })))?
        .await
        .map(|_| ())
}

#[cfg(test)]
#[path = "agent_monitor/tests.rs"]
mod tests;
