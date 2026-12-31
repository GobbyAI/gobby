//! The agent monitor's resume of parked runs that no task owns. Dormant until its cut is made
//! active.

use std::io;
use std::sync::Arc;

use super::natives::{NativeContext, NativeEntry};
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop, agent_monitor, unhealthy_agents};
use crate::agent_spawn::SpawnSlot;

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
    context
        .family
        .and_then(|family| family.extension::<SpawnSlot>())
        .ok_or_else(|| io::Error::other("the parked run resume requires the spawn slot"))?;
    Ok(Arc::new(ResumeStep))
}

struct ResumeStep;

impl NativeStep for ResumeStep {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(async {
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: Some(0),
            }
        })
    }
}
