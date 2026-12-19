//! The agent and subagent lane: background wait clearing.

use std::sync::Arc;

use super::{BackgroundWaits, LaneHandles};

mod background_waits;
#[cfg(test)]
mod tests;

pub(super) fn background_waits(handles: &LaneHandles) -> Arc<dyn BackgroundWaits> {
    Arc::new(background_waits::PoolBackgroundWaits::new(Arc::clone(
        &handles.pool,
    )))
}
