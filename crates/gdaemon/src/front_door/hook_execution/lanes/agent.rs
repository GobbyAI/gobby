//! The agent and subagent lane: background wait clearing, and the agent host services, which
//! store attention self-reports and schedule boundary summaries.

use std::sync::Arc;

use super::{BackgroundWaits, LaneHandles, SummaryScheduler};
use crate::hook_handlers::composer::agent_ports::AgentHostServices;

mod background_waits;
mod host;
#[cfg(test)]
mod tests;

pub(super) fn background_waits(handles: &LaneHandles) -> Arc<dyn BackgroundWaits> {
    Arc::new(background_waits::PoolBackgroundWaits::new(Arc::clone(
        &handles.pool,
    )))
}

/// The host services store self-reports in the hub's attention store and send every summary
/// request to `summaries`.
pub(super) fn agent_host(
    handles: &LaneHandles,
    summaries: Arc<dyn SummaryScheduler>,
) -> Arc<dyn AgentHostServices> {
    Arc::new(host::HubAgentHost::new(
        Arc::clone(&handles.attention),
        summaries,
    ))
}
