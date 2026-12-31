//! The agent monitor's resume of parked runs that no task owns. Dormant until its cut is made
//! active.

use std::io;
use std::sync::Arc;

use super::natives::{NativeContext, NativeEntry};
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop, agent_monitor, unhealthy_agents};
use crate::agent_spawn::{SpawnError, SpawnHost, SpawnSlot};

pub(super) const ENTRY: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "parked-non-task-resume",
    Some("agents"),
    false,
    step,
)
.cut(unhealthy_agents::CUT, cut_active);

fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let slot = context
        .family
        .and_then(|family| family.extension::<SpawnSlot>())
        .ok_or_else(|| io::Error::other("the parked run resume requires the spawn slot"))?;
    Ok(Arc::new(ResumeStep { slot }))
}

struct ResumeStep {
    slot: Arc<SpawnSlot>,
}

/// Settling comes first on every pass: a successor whose terminal is still in doubt is left for a
/// later one, and nothing else ends it.
async fn resume(host: &SpawnHost) -> Result<usize, SpawnError> {
    host.settle_relaunches().await?;
    host.retry_parked().await
}

impl NativeStep for ResumeStep {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let host = self.slot.borrow().clone();
        Box::pin(async move {
            let relaunched = match host {
                Some(host) => resume(&host).await.unwrap_or_else(|error| {
                    // As in Python, a failed pass is logged and the monitor goes on.
                    tracing::warn!(%error, "Failed to resume parked agent runs");
                    0
                }),
                None => 0,
            };
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: Some(relaunched as u64),
            }
        })
    }
}
