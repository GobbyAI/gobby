//! Dormant entry points for the autonomous stuck-agent and provider-stall passes.

use std::io;
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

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

pub(crate) type CheckpointEffect = dyn for<'a> Fn(&'a Pool, &'a Path, Uuid, Option<Uuid>, Uuid) -> BoxFut<'a, anyhow::Result<()>>
    + Send
    + Sync;

/// The Git checkpoint effect receives a path only after the monitor qualifies its ownership.
pub(crate) struct MonitorCheckpoint(pub(crate) Arc<CheckpointEffect>);

/// Supplies wall time alongside the prompt host's monotonic clock.
pub(crate) struct MonitorWallClock(pub(crate) Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>);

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
    let checkpoint = family.extension::<MonitorCheckpoint>();
    let _checkpoint_effect = checkpoint.as_ref().map(|checkpoint| &checkpoint.0);
    let clock = family.extension::<MonitorWallClock>();
    let _wall_clock = clock.as_ref().map(|clock| &clock.0);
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
