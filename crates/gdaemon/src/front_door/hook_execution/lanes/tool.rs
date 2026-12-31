//! The tool lane: before-tool and after-tool ownership. Unbound: nothing bound, as the door
//! does today; the lane's slot arrives with the door's composition.

use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableError;
use gobby_ingress::seams::HandlerError;
use gobby_workflows::engine::observers::task_bindings::{
    self as lifecycle, AdmittedSession, BindingStart,
};
use gobby_workflows::event::HookEvent;
use uuid::Uuid;

use super::{LaneHandles, ToolAttribution};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::composer::tool_ports::ToolServices;
use crate::hook_handlers::tool::BeforeToolOwnershipError;
use crate::startup::readiness::{ProbeError, postgres_error_class};

/// Handler texts name no variables, SQL or store error: the session's state stays private.
const SNAPSHOT_UNAVAILABLE: &str = "task binding checkout snapshot unavailable";
const STORE_UNAVAILABLE: &str = "task binding store unavailable";

fn handler(message: &str) -> BeforeToolOwnershipError {
    BeforeToolOwnershipError::Handler(HandlerError::Handler {
        message: message.into(),
    })
}

/// The refusal of a call whose binding could not start: unlike [`handler`]'s, it stops the tool.
/// Documented difference: Python lets the call run without a binding.
fn not_started(message: &str) -> BeforeToolOwnershipError {
    BeforeToolOwnershipError::Handler(HandlerError::SeamUnavailable {
        message: message.into(),
    })
}

fn store_unavailable(session: Uuid, error: SessionVariableError) -> BeforeToolOwnershipError {
    warn_store_failure(session, error);
    handler(STORE_UNAVAILABLE)
}

/// Log a failed binding write by its class alone: the error itself can carry SQL, a server
/// message or variable names.
fn warn_store_failure(session: Uuid, error: SessionVariableError) {
    let error_class = match error {
        SessionVariableError::Transaction(TransactionError::Pool(error)) => {
            postgres_error_class(&ProbeError::Pool(error))
        }
        SessionVariableError::Transaction(
            TransactionError::Server(error) | TransactionError::IndeterminateCommit(error),
        ) => postgres_error_class(&ProbeError::Database(error)),
        SessionVariableError::Transaction(_) => "transaction refused".into(),
        SessionVariableError::Decode(_) => "invalid stored payload".into(),
        SessionVariableError::Undeclared(_) => "undeclared variable".into(),
    };
    tracing::warn!(session_id = %session, %error_class, "Failed to update the task tool binding");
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
                    .map_err(|error| store_unavailable(owner.session, error));
            }
            let admitted = AdmittedSession {
                session_id: owner.session,
                execution_machine_id: self.execution_machine,
                project_id: owner.scope.project_id,
                source: owner.source,
                external_id: owner.external_id,
            };
            match lifecycle::start(self.pool, admitted, event).await {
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
                // another machine than this delivery's trusted one, the session no longer matches
                // its admission, or the snapshot failed, so nothing is admitted or written.
                Ok(BindingStart::CheckoutSnapshotUnavailable) => {
                    tracing::warn!(
                        session_id = %owner.session,
                        reason = %"checkout snapshot unavailable",
                        "Failed to update the task tool binding"
                    );
                    Err(not_started(SNAPSHOT_UNAVAILABLE))
                }
                Err(error) => {
                    warn_store_failure(owner.session, error);
                    Err(not_started(STORE_UNAVAILABLE))
                }
            }
        })
    }

    fn complete_shell_binding<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        event: &'a HookEvent,
        cutoff: Instant,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>> {
        Box::pin(async move {
            lifecycle::complete_until(self.pool, owner.session, event, cutoff)
                .await
                .map_err(|error| store_unavailable(owner.session, error))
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
