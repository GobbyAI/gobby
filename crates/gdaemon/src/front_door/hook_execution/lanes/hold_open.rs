//! The hold-open lane: interactive decisions held on a translated answer. Unbound: every answer
//! is kept as translated, as the door does today.

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};

use super::{HoldInput, HoldOpen, LaneHandles};

pub(super) fn hold_open(_handles: &LaneHandles) -> Arc<dyn HoldOpen> {
    Arc::new(UnboundHoldOpen)
}

struct UnboundHoldOpen;

impl HoldOpen for UnboundHoldOpen {
    fn hold<'a>(
        &'a self,
        _input: HoldInput<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<Map<String, Value>>>> {
        Box::pin(async { Ok(None) })
    }
}
