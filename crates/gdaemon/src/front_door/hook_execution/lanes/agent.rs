//! The agent and subagent lane: background wait clearing. Unbound: nothing cleared, as the
//! door does today.

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;

use super::{BackgroundWaits, LaneHandles};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

pub(super) fn background_waits(_handles: &LaneHandles) -> Arc<dyn BackgroundWaits> {
    Arc::new(UnboundBackgroundWaits)
}

struct UnboundBackgroundWaits;

impl BackgroundWaits for UnboundBackgroundWaits {
    fn clear<'a>(&'a self, _binding: WakeBinding<'a>) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }
}
