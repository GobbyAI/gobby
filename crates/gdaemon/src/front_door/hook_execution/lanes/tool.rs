//! The tool lane: before-tool and after-tool ownership. Unbound: nothing bound, as the door
//! does today; the lane's slot arrives with the door's composition.

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::engine::observers::task_bindings::{self as lifecycle, BindingStart};
use gobby_workflows::event::HookEvent;
use uuid::Uuid;

use super::{LaneHandles, ToolAttribution};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::composer::tool_ports::ToolServices;
use crate::hook_handlers::tool::BeforeToolOwnershipError;

/// Handler texts name no variables, SQL or store error: the session's state stays private.
const SNAPSHOT_UNAVAILABLE: &str = "task binding checkout snapshot unavailable";
const STORE_UNAVAILABLE: &str = "task binding store unavailable";

fn handler(message: &str) -> BeforeToolOwnershipError {
    BeforeToolOwnershipError::Handler(HandlerError::Handler {
        message: message.into(),
    })
}

pub(super) fn bind(_handles: &LaneHandles) {}

/// The tool services one delivery's ownership ports call. Task bindings belong to this lane;
/// project resolution, normalization and handoff scheduling go to the tool attribution lane.
pub struct LaneToolServices<'a> {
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
        Box::pin(async move {
            if !start {
                return lifecycle::complete(self.pool, owner.session, event)
                    .await
                    .map_err(|_| handler(STORE_UNAVAILABLE));
            }
            match lifecycle::start(self.pool, owner.session, self.execution_machine, event).await {
                Ok(BindingStart::Accepted) => Ok(()),
                // task_tool_bindings.py:276-284.
                Ok(BindingStart::StaleNativeAgents(calls)) => {
                    Err(BeforeToolOwnershipError::Refused(format!(
                        "Native agent calls {} lost task ownership; use claim_task to restore \
                         ownership or stop the native agent before retrying its edit.",
                        calls.join(", ")
                    )))
                }
                // checkout_task_attribution.py:53, surfaced by _tool.py as the refusal text.
                Ok(BindingStart::MissingSelectedTask(task)) => Err(
                    BeforeToolOwnershipError::Refused(format!("Task {task} not found")),
                ),
                // Hardening with no Python counterpart: the session's checkouts resolve on
                // another machine than this delivery's trusted one, or their snapshot failed,
                // so nothing is admitted or written.
                Ok(BindingStart::CheckoutSnapshotUnavailable) => Err(handler(SNAPSHOT_UNAVAILABLE)),
                Err(_) => Err(handler(STORE_UNAVAILABLE)),
            }
        })
    }

    fn schedule_handoff<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.attribution.schedule_handoff(owner, event)
    }

    fn normalize<'a>(
        &'a self,
        scope: EpochScope,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.attribution.normalize(scope, event)
    }
}

#[cfg(test)]
mod tests;
