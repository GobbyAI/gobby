//! The tool attribution lane: project resolution, event normalization, handoff scheduling,
//! shell receipts, edit index notification and skill metadata. Unbound: no project, the event
//! unchanged, no handoff, no receipts, no notification and no skills, as the door does today.
//! It never refuses.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use gobby_core::{hook_ledger::EpochScope, postgres_pool::Transaction, route_family::BoxFut};
use gobby_ingress::handlers::skill_interceptor::{
    InstalledSkill, SkillInterceptionError, SkillMetadataSource,
};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::event::HookEvent;
use uuid::Uuid;

use super::{AttributionBundle, LaneHandles, ToolAttribution, WorkerHandoff};
use crate::hook_handlers::{
    composer::provider_recovery::WakeBinding,
    shell_receipts::{OwnedPath, ShellCheckout, ShellEdits, ShellWriteLedger},
};

#[cfg(test)]
mod tests;

/// The task edit ledger the lane's shell receipt owner writes through.
pub struct LaneShellLedger;

impl ShellWriteLedger for LaneShellLedger {
    async fn claimed_paths(
        &self,
        _txn: &Transaction<'_>,
        _checkout: ShellCheckout<'_>,
    ) -> anyhow::Result<BTreeMap<String, OwnedPath>> {
        Ok(BTreeMap::new())
    }

    async fn held_paths(
        &self,
        _txn: &Transaction<'_>,
        _checkout: ShellCheckout<'_>,
        _paths: &BTreeSet<String>,
    ) -> anyhow::Result<BTreeSet<String>> {
        Ok(BTreeSet::new())
    }

    async fn record(&self, _txn: &Transaction<'_>, _edits: ShellEdits<'_>) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Handoffs are scheduled through `worker_handoff`; unbound, none is scheduled.
pub(super) fn services(
    _handles: &LaneHandles,
    _worker_handoff: Arc<dyn WorkerHandoff>,
) -> Arc<dyn ToolAttribution + Send> {
    Arc::new(UnboundAttribution)
}

/// The owners for one delivery; `scope` is that delivery's, never cached.
pub(super) fn bundle<'a>(
    _handles: &'a LaneHandles,
    services: &'a dyn ToolAttribution,
    _scope: HookMutationScope,
) -> AttributionBundle<'a> {
    AttributionBundle {
        services,
        receipts: None,
        notify_index: None,
        skills: services,
    }
}

struct UnboundAttribution;

impl ToolAttribution for UnboundAttribution {
    fn resolve_project<'a>(
        &'a self,
        _cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>> {
        Box::pin(async { Ok(None) })
    }

    fn normalize<'a>(
        &'a self,
        _scope: EpochScope,
        _event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }

    fn schedule_handoff<'a>(
        &'a self,
        _owner: WakeBinding<'a>,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }
}

impl SkillMetadataSource for UnboundAttribution {
    fn installed(
        &self,
        _project: Option<Uuid>,
        _require_complete: bool,
    ) -> BoxFut<'_, Result<Vec<InstalledSkill>, SkillInterceptionError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn exclusions(
        &self,
        _session: Uuid,
        _project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<String>, HandlerError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}
