//! The tool attribution lane: project resolution, event normalization, handoff scheduling,
//! shell receipts, edit index notification and skill metadata. Unbound: no project, the event
//! unchanged, no handoff, no receipts, no notification and no skills, as the door does today.
//! It never refuses.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use gobby_core::{postgres_pool::Transaction, route_family::BoxFut};
use gobby_ingress::handlers::skill_interceptor::{
    InstalledSkill, SkillInterceptionError, SkillMetadataSource,
};
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::HookEvent;
use uuid::Uuid;

use super::{AttributionBundle, LaneHandles, ToolAttribution};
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

pub(super) fn services(_handles: &LaneHandles) -> Arc<dyn ToolAttribution + Send> {
    Arc::new(UnboundAttribution)
}

pub(super) fn bundle<'a>(
    _handles: &'a LaneHandles,
    services: &'a dyn ToolAttribution,
) -> AttributionBundle<'a> {
    AttributionBundle {
        services,
        receipts: None,
        notify_index: None,
        skills: &UnboundAttribution,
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

    fn normalize<'a>(&'a self, _event: &'a mut HookEvent) -> BoxFut<'a, Result<(), HandlerError>> {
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
