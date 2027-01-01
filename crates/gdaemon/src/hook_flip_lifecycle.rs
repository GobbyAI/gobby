//! The hooks flip's dormant lifecycle: the hub inbox drain, built only when the hooks family
//! resolves to Native, the admitted dispatcher its hook envelopes run through, and the
//! shutdown order of the rule passes' allow audit and the drain.
//!
//! The hooks switch owns startup recovery registration.

use crate::{
    front_door::hook_runtime::{allow_audit::AllowAuditCounts, policy::RulePasses},
    hook_inbox_drain::{
        DispatchOutcome, HubInboxDrain, ReplayBinding, ReplayDispatch, replay_target,
    },
};
use gobby_core::{
    bootstrap::RouteBackend, family::lifecycle::HookError, hook_ledger::EpochScope,
    machine::read_machine_id_from_home, postgres_pool::Pool, route_family::BoxFut,
};
use serde_json::{Map, Value};
use std::{path::PathBuf, sync::Arc, time::Duration};
use uuid::Uuid;

/// The rule passes and, under a Native hooks backend, the hub inbox drain. One owner shuts
/// both down: the allow audit drains before the drain stops.
pub struct HookFlipLifecycle {
    passes: RulePasses,
    drain: Option<Arc<HubInboxDrain>>,
}

impl HookFlipLifecycle {
    /// `backend` is the hooks family's resolved backend; `drain` builds the drain and runs only
    /// for Native. Proxy and Compare build none.
    pub fn new(
        backend: RouteBackend,
        passes: RulePasses,
        drain: impl FnOnce() -> HubInboxDrain,
    ) -> Self {
        let drain = (backend == RouteBackend::Native && !cfg!(windows)).then(drain);
        Self::with_drain(passes, drain)
    }

    pub(crate) fn with_drain(passes: RulePasses, drain: Option<HubInboxDrain>) -> Self {
        let drain = drain.map(Arc::new);
        Self { passes, drain }
    }

    pub fn passes(&self) -> &RulePasses {
        &self.passes
    }

    pub fn drain(&self) -> Option<&HubInboxDrain> {
        self.drain.as_deref()
    }

    pub(crate) fn shared_drain(&self) -> Option<Arc<HubInboxDrain>> {
        self.drain.clone()
    }

    /// Drains the allow audit within its own deadline, then stops the drain within `timeout`:
    /// every later pass is refused and the owned pass tasks end.
    pub async fn shutdown(&self, timeout: Duration) -> (AllowAuditCounts, Result<(), HookError>) {
        let counts = self.passes.allow_audit.shutdown().await;
        let stopped = match &self.drain {
            Some(drain) => drain.stop(timeout).await,
            None => Ok(()),
        };
        (counts, stopped)
    }
}

/// The admitted dispatcher: holds each replayed envelope to the binding the drain checked, then
/// runs it through `inner`. A replay outside its binding answers
/// [`DispatchOutcome::BindingChanged`] before `inner` runs, so nothing settles and the envelope
/// stays, unmarked.
///
/// Bound: the envelope's target row, reread under a row lock, must be the bound session on the
/// binding's machine and project. Unbound: the target must still have no row, and the
/// envelope's machine must name the hub this home's `machine_id` names, which must be the
/// binding's hub, before admission runs on the hub machine alone. The row lock ends before
/// `inner` runs; each effect's own fence holds its write to the binding.
pub struct AdmittedDispatch {
    pool: Arc<Pool>,
    gobby_home: PathBuf,
    inner: Arc<dyn ReplayDispatch>,
}

impl AdmittedDispatch {
    pub fn new(pool: Arc<Pool>, gobby_home: PathBuf, inner: Arc<dyn ReplayDispatch>) -> Self {
        Self {
            pool,
            gobby_home,
            inner,
        }
    }

    async fn admits(&self, envelope: &Value, binding: ReplayBinding) -> bool {
        let Some(envelope) = envelope.as_object() else {
            return false;
        };
        let target = match replay_target(&self.pool, binding.hub_machine, envelope).await {
            Ok(target) => target,
            Err(error) => {
                tracing::warn!(target: "gobby.hooks", "cannot recheck replay target: {error:#}");
                return false;
            }
        };
        match (binding.mutation_scope(), target) {
            (Some((session, scope)), Some(target)) => {
                target.id == session
                    && target.machine_id == scope.machine_id
                    && target.project_id == scope.project_id
            }
            (None, None) => self.hub_admits(envelope, binding.hub_machine).await,
            _ => false,
        }
    }

    /// The envelope names this home's hub, which is the binding's hub, and admission on that
    /// machine alone is local. An unreadable home or a foreign, missing or non-UUID envelope
    /// machine refuses before admission runs.
    async fn hub_admits(&self, envelope: &Map<String, Value>, bound_hub: Uuid) -> bool {
        let home = self.gobby_home.clone();
        let Ok(Ok(hub_text)) =
            tokio::task::spawn_blocking(move || read_machine_id_from_home(&home)).await
        else {
            return false;
        };
        let Ok(hub) = Uuid::try_parse(&hub_text) else {
            return false;
        };
        let named = envelope
            .get("input_data")
            .and_then(|data| data.get("machine_id"))
            .and_then(Value::as_str)
            .and_then(|named| Uuid::try_parse(named).ok());
        if hub != bound_hub || named != Some(hub) {
            return false;
        }
        matches!(
            EpochScope::admit(Some(&hub_text), None, Ok(hub_text.as_str())),
            Ok(EpochScope::Local)
        )
    }
}

impl ReplayDispatch for AdmittedDispatch {
    fn recover_end(
        &self,
        pending: crate::hook_inbox_drain::session_end::PendingEnd,
    ) -> BoxFut<'_, DispatchOutcome> {
        self.inner.recover_end(pending)
    }

    fn dispatch<'a>(
        &'a self,
        envelope_id: &'a str,
        envelope: &'a Value,
        binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        Box::pin(async move {
            if self.admits(envelope, binding).await {
                self.inner.dispatch(envelope_id, envelope, binding).await
            } else {
                DispatchOutcome::BindingChanged
            }
        })
    }

    fn close_archived<'a>(
        &'a self,
        envelope: &'a Value,
        binding: ReplayBinding,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            anyhow::ensure!(
                self.admits(envelope, binding).await,
                "the archived hook's binding changed"
            );
            self.inner.close_archived(envelope, binding).await
        })
    }
}
