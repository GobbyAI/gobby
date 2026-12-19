//! The tool lane: before-tool and after-tool ownership. Unbound: nothing bound, as the door
//! does today; the lane's slot arrives with the door's composition.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::HookEvent;
use uuid::Uuid;

use super::{LaneHandles, ToolAttribution};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::composer::tool_ports::ToolServices;
use crate::hook_handlers::tool::BeforeToolOwnershipError;

pub(super) fn bind(_handles: &LaneHandles) {}

/// The tool services one delivery's ownership ports call. Task bindings belong to this lane;
/// project resolution, normalization and handoff scheduling go to the tool attribution lane.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "bound by the door composition in S-b")
)]
pub(super) struct LaneToolServices<'a> {
    pub(super) pool: &'a Pool,
    /// The trusted machine resolving the session's checkouts: the hub for a local delivery,
    /// the node for a remote one, never the session row's own machine.
    pub(super) execution_machine: Uuid,
    pub(super) attribution: &'a dyn ToolAttribution,
}

impl ToolServices for LaneToolServices<'_> {
    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>> {
        self.attribution.resolve_project(cwd)
    }

    fn task_binding<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        event: &'a HookEvent,
        start: bool,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>> {
        // Unbound until the lane lands: no binding is written, as the door does today.
        let _ = (self.pool, self.execution_machine, owner, event, start);
        Box::pin(async { Ok(()) })
    }

    fn schedule_handoff<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.attribution.schedule_handoff(owner, event)
    }

    fn normalize<'a>(&'a self, event: &'a mut HookEvent) -> BoxFut<'a, Result<(), HandlerError>> {
        self.attribution.normalize(event)
    }
}

#[cfg(test)]
mod tests;
