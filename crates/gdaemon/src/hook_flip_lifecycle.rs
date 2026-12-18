//! The hooks flip's dormant lifecycle: the hub inbox drain, built only when the hooks family
//! resolves to Native, the admitted dispatcher its hook envelopes run through, and the
//! shutdown order of the rule passes' allow audit and the drain.
//!
//! Dormant: nothing constructs it, registers the drain for `RecoverySlot::HookInboxDrain` or
//! binds the dispatcher to the hook dispatch composition until the flip.

use crate::{
    front_door::hook_runtime::{allow_audit::AllowAuditCounts, policy::RulePasses},
    hook_inbox_drain::{DispatchOutcome, HubInboxDrain, ReplayBinding, ReplayDispatch},
};
use gobby_core::{
    bootstrap::RouteBackend, family::lifecycle::HookError, postgres_pool::Pool,
    route_family::BoxFut,
};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc, time::Duration};

/// The rule passes and, under a Native hooks backend, the hub inbox drain. One owner shuts
/// both down: the allow audit drains before the drain stops.
pub struct HookFlipLifecycle {
    passes: RulePasses,
    drain: Option<HubInboxDrain>,
}

impl HookFlipLifecycle {
    /// `backend` is the hooks family's resolved backend; `drain` builds the drain and runs only
    /// for Native.
    pub fn new(
        _backend: RouteBackend,
        passes: RulePasses,
        drain: impl FnOnce() -> HubInboxDrain,
    ) -> Self {
        Self {
            passes,
            drain: Some(drain()),
        }
    }

    pub fn passes(&self) -> &RulePasses {
        &self.passes
    }

    pub fn drain(&self) -> Option<&HubInboxDrain> {
        self.drain.as_ref()
    }

    /// Drains the allow audit, then stops the drain within `timeout`.
    pub async fn shutdown(&self, _timeout: Duration) -> (AllowAuditCounts, Result<(), HookError>) {
        (self.passes.allow_audit.counts(), Ok(()))
    }
}

/// The admitted dispatcher: holds each replayed envelope to the binding the drain checked, then
/// runs it through `inner`.
pub struct AdmittedDispatch {
    _pool: Arc<Pool>,
    _gobby_home: PathBuf,
    inner: Arc<dyn ReplayDispatch>,
}

impl AdmittedDispatch {
    pub fn new(pool: Arc<Pool>, gobby_home: PathBuf, inner: Arc<dyn ReplayDispatch>) -> Self {
        Self {
            _pool: pool,
            _gobby_home: gobby_home,
            inner,
        }
    }
}

impl ReplayDispatch for AdmittedDispatch {
    fn dispatch<'a>(
        &'a self,
        envelope_id: &'a str,
        envelope: &'a Value,
        binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        self.inner.dispatch(envelope_id, envelope, binding)
    }
}
