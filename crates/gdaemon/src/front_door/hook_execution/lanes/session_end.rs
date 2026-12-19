//! The session-end lane: the session processor slot. Unbound: no processor, as the door has
//! none today.

use std::sync::Arc;

use gobby_sessions::processor::Processor;

use super::LaneHandles;

pub(super) fn processor(_handles: &LaneHandles) -> Option<Arc<Processor>> {
    None
}
