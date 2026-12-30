//! The agent monitor's `trust-prompts`, `approval-prompts`, `queued-continuation-prompts` and
//! `periodic-enters` steps (#27256). Dormant until their cut is made active.
//!
//! They read the panes of this machine's active runs and type the keys that Python types
//! (`src/gobby/agents/terminal_prompt_monitor.py`).

use std::io;
use std::sync::Arc;
use std::time::Instant;

use gobby_core::machine::read_machine_id_from_home;
use uuid::Uuid;

use super::natives::{NativeContext, NativeEntry};
use super::run_lease::RunLease;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop, agent_monitor, unhealthy_agents};
use crate::front_door::hook_execution::lanes::LaneHandles;
use crate::run_terminal::RunHost;
use crate::wake_host::TerminalRoute;

pub(super) const TRUST: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "trust-prompts",
    Some("agents"),
    false,
    trust_prompts,
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const APPROVAL: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "approval-prompts",
    Some("agents"),
    false,
    approval_prompts,
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const QUEUED_CONTINUATION: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "queued-continuation-prompts",
    Some("agents"),
    false,
    queued_continuation_prompts,
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const PERIODIC_ENTER: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "periodic-enters",
    Some("agents"),
    false,
    periodic_enters,
)
.cut(unhealthy_agents::CUT, cut_active);

fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

/// What the prompt steps read panes and type keys through. The steps of one daemon share it.
pub(crate) struct PromptHost {
    pub(crate) route: Arc<dyn TerminalRoute>,
    pub(crate) screen: Arc<dyn RunHost>,
    pub(crate) clock: Arc<dyn Fn() -> Instant + Send + Sync>,
}

/// Builds the step that answers folder trust prompts.
pub(crate) fn trust_prompts(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::Trust)
}

/// Builds the step that answers approval prompts.
pub(crate) fn approval_prompts(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::Approval)
}

/// Builds the step that observes queued continuation prompts.
pub(crate) fn queued_continuation_prompts(
    context: &NativeContext<'_>,
) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::QueuedContinuation)
}

/// Builds the step that sends the periodic Enter.
pub(crate) fn periodic_enters(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    step(context, Work::PeriodicEnter)
}

#[derive(Clone, Copy)]
enum Work {
    Trust,
    Approval,
    QueuedContinuation,
    PeriodicEnter,
}

/// Refuses when any input is missing.
fn step(context: &NativeContext<'_>, work: Work) -> io::Result<Arc<dyn NativeStep>> {
    let refused =
        |what: &str| io::Error::other(format!("answering the agents' prompts requires {what}"));
    let fence = context.fence.ok_or_else(|| refused("a lease fence"))?;
    let family = context.family.ok_or_else(|| refused("a family context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| refused("the shared serve pool"))?;
    let lease = RunLease::new(pool, fence)
        .ok_or_else(|| refused("the serve pool armed with the lease fence"))?;
    let host = family
        .extension::<PromptHost>()
        .ok_or_else(|| refused("the daemon's prompt host"))?;
    let lanes = family
        .extension::<LaneHandles>()
        .ok_or_else(|| refused("the lane handles"))?;
    let machine_id = read_machine_id_from_home(context.home)
        .ok()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| refused("this machine's id"))?;
    Ok(Arc::new(PromptStep {
        lease,
        host,
        lanes,
        machine_id,
        work,
    }))
}

struct PromptStep {
    lease: RunLease,
    host: Arc<PromptHost>,
    lanes: Arc<LaneHandles>,
    machine_id: Uuid,
    work: Work,
}

impl NativeStep for PromptStep {
    /// Reads no pane and types no key yet.
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(self.lease.clone().run(async move {
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: Some(0),
            }
        }))
    }
}
