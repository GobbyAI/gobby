//! The session-end lane: the session processor slot and the end services. Unbound: no
//! processor, as the door has none today, and every end service refuses as unbound.

use std::sync::Arc;

use gobby_agents::termination::EndedRunAction;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::processor::Processor;

use super::LaneHandles;
use crate::hook_handlers::composer::end_ports::{EndRun, EndServices};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::session_end::{SessionEndStep, SessionEndTerminal};
use crate::hook_session_end::SessionEndTermination;

pub(super) fn processor(_handles: &LaneHandles) -> Option<Arc<Processor>> {
    None
}

pub(super) fn end_services(_handles: &LaneHandles) -> Arc<dyn EndServices + Send + Sync> {
    Arc::new(UnboundEnd)
}

struct UnboundEnd;

impl EndServices for UnboundEnd {
    fn apply<'a>(
        &'a self,
        _owner: WakeBinding<'a>,
        _step: SessionEndStep<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Err(unbound()) })
    }

    fn attested_turns<'a>(
        &'a self,
        _owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<u32, HandlerError>> {
        Box::pin(async { Err(unbound()) })
    }

    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError> {
        Err(unbound())
    }

    fn live_terminal<'a>(
        &'a self,
        _owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<SessionEndTerminal>, HandlerError>> {
        Box::pin(async { Err(unbound()) })
    }

    fn admit_run<'a>(
        &'a self,
        _owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<EndRun<'a>>, HandlerError>> {
        Box::pin(async { Err(unbound()) })
    }

    /// Unreachable: an unbound lane admits no run to terminate.
    fn termination(&self, _attested_turns: Option<u32>) -> SessionEndTermination<'_> {
        SessionEndTermination {
            action: EndedRunAction::Complete,
            result: None,
            tool_calls_count: 0,
            turns_used: 0,
            sandbox_violations: None,
            held_terminals: &[],
        }
    }
}

fn unbound() -> HandlerError {
    HandlerError::SeamUnavailable {
        message: "the session-end lane is unbound".to_owned(),
    }
}
