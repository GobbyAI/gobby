//! Dormant entry points for the autonomous stuck-agent and provider-stall passes.

use std::io;
use std::sync::Arc;

use super::natives::{NativeContext, NativeEntry};
use super::prompt_steps::PromptHost;
use super::run_lease::RunLease;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop, agent_monitor, unhealthy_agents};

pub(super) const AUTONOMOUS_STUCK: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "autonomous-stuck-agents",
    Some("agents"),
    false,
    autonomous_stuck_agents,
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const PROVIDER_STALLS: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "provider-stalls",
    Some("agents"),
    false,
    provider_stalls,
)
.cut(unhealthy_agents::CUT, cut_active);

fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

pub(crate) fn autonomous_stuck_agents(
    context: &NativeContext<'_>,
) -> io::Result<Arc<dyn NativeStep>> {
    step(context)
}

pub(crate) fn provider_stalls(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context)
}

fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let missing = |input: &str| io::Error::other(format!("the agent monitor requires {input}"));
    let family = context.family.ok_or_else(|| missing("a family context"))?;
    let pool = family.serve_pool().ok_or_else(|| missing("a serve pool"))?;
    let fence = context.fence.ok_or_else(|| missing("a lease fence"))?;
    let lease = RunLease::new(pool, fence).ok_or_else(|| missing("an armed serve pool"))?;
    family
        .extension::<PromptHost>()
        .ok_or_else(|| missing("a prompt host"))?;
    Ok(Arc::new(MonitorStep(lease)))
}

struct MonitorStep(RunLease);

impl NativeStep for MonitorStep {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(self.0.clone().run(async {
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: Some(0),
            }
        }))
    }
}
