//! Dormant Sessions owner for hook preparation.

use gobby_core::{hook_ledger::EpochScope, postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        coordinator::{StartupKey, StartupMark, StartupRegistration},
        lookup::{BindingRow, BoundSession},
        preparation::{PreparationEffect, PreparationOwner, SelectedSession, Selection},
    },
};
use gobby_sessions::hook_rows::{HookMutationScope, HookRows};
use gobby_workflows::{
    engine::{driver::PassProject, tool_class::ToolClassPolicy},
    event::{HookEvent, HookEventType, HookResponse},
};
use serde_json::Value;
use uuid::Uuid;

use crate::hook_preparation_reads::read_preparation_selection;
use crate::hook_startup_registration::HookStartupRegistration;

/// Binds the session-row preparation effects to the admitted project's Sessions owner.
pub struct HookPreparationOwner<'a> {
    startup: HookStartupRegistration<'a>,
    rows: &'a HookRows<'a>,
    hub_machine: Uuid,
    project: PassProject,
}

impl<'a> HookPreparationOwner<'a> {
    pub fn new(
        pool: &'a Pool,
        rows: &'a HookRows<'a>,
        hub_machine: Uuid,
        project: PassProject,
    ) -> Self {
        Self {
            startup: HookStartupRegistration::new(pool, rows),
            rows,
            hub_machine,
            project,
        }
    }
}

impl StartupRegistration for HookPreparationOwner<'_> {
    fn read_mark<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        self.startup.read_mark(key)
    }

    fn register<'a>(
        &'a self,
        key: StartupKey<'a>,
        event: &'a HookEvent,
        mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        self.startup.register(key, event, mark)
    }

    fn delete_mark<'a>(&'a self, key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        self.startup.delete_mark(key)
    }
}

impl PreparationOwner for HookPreparationOwner<'_> {
    fn select<'a>(
        &'a self,
        event: &'a HookEvent,
        scope: EpochScope,
        how: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        Box::pin(read_preparation_selection(
            self.rows,
            scope.machine().unwrap_or(self.hub_machine),
            self.project,
            event,
            how,
        ))
    }

    fn effect<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        session: Option<&'a BoundSession>,
        effect: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            let backfill = match effect {
                PreparationEffect::BackfillTerminal => true,
                PreparationEffect::ReviveExpired
                    if event.event_type == HookEventType::SessionEnd =>
                {
                    return Ok(None);
                }
                PreparationEffect::ReviveExpired => false,
                _ => return Err(DispatchError::SeamUnavailable),
            };
            let Some(session) = session else {
                return Ok(None);
            };
            let PassProject::Project(project) = self.project else {
                return Err(DispatchError::CallerScopeRefused);
            };
            let id = Uuid::parse_str(&session.row().id)
                .map_err(|_| DispatchError::CallerScopeRefused)?;
            let mutation_scope = HookMutationScope {
                machine_id: scope.machine().unwrap_or(self.hub_machine),
                project_id: project,
            };
            if backfill {
                let context = event
                    .data
                    .get("terminal_context")
                    .and_then(Value::as_object);
                self.rows
                    .backfill_terminal_context_in_scope(id, mutation_scope, context)
                    .await
            } else {
                self.rows
                    .revive_expired_terminal_session_in_scope(id, mutation_scope)
                    .await
            }
            .map_err(storage_unavailable)?
            .ok_or(DispatchError::CallerScopeRefused)?;
            Ok(None)
        })
    }

    fn reconcile<'a>(&'a self, _event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>> {
        unavailable()
    }

    fn tool_classes<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        unavailable()
    }
}

fn unavailable<T: 'static>() -> BoxFut<'static, Result<T, DispatchError>> {
    Box::pin(async { Err(DispatchError::SeamUnavailable) })
}

fn storage_unavailable(error: impl std::fmt::Display) -> DispatchError {
    tracing::debug!(%error, "Hook preparation session storage unavailable");
    DispatchError::SeamUnavailable
}
