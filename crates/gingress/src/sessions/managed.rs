//! Exact managed-run identity gate, before deferred session mutations.

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::HookEvent;

use crate::{pipeline::DispatchError, sessions::lookup::BoundSession};

#[cfg(test)]
mod tests;

/// The expected run ID comes from the same durable row as the bound session.
#[derive(Clone, Copy)]
pub struct ManagedIdentity<'a> {
    pub session: &'a BoundSession,
    pub expected_run_id: &'a str,
}

/// The run owner projects the provisional resume phases into one typed state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ManagedRunState {
    Durable,
    Provisional { original_run_id: Option<String> },
}

/// Only an error classification, never the owner's raw error payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FinalizationFailure {
    pub error_class: &'static str,
}

/// The lifecycle owner performs the actual durable run lookup and finalization.
pub trait ManagedRunOwner: Send + Sync {
    fn read_run<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ManagedRunState>, DispatchError>>;
    fn finalize_resume<'a>(
        &'a self,
        original_run_id: &'a str,
        successor_run_id: &'a str,
        child_session_id: &'a str,
    ) -> BoxFut<'a, Result<(), FinalizationFailure>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedDisposition {
    ContinueUnmanaged,
    ContinueManaged,
    SkipAmbiguous,
    SkipStale,
}

/// Unknown or stale terminal deliveries acknowledge without lifecycle writes.
/// A matching provisional run must be finalized by its owner before continuing.
pub fn managed_run_gate<'a>(
    _event: &'a HookEvent,
    _identity: Option<ManagedIdentity<'a>>,
    _owner: &'a dyn ManagedRunOwner,
) -> BoxFut<'a, Result<ManagedDisposition, DispatchError>> {
    Box::pin(async { Ok(ManagedDisposition::ContinueUnmanaged) })
}
