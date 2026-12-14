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
use gobby_sessions::hook_rows::HookRows;
use gobby_workflows::{
    engine::{driver::PassProject, tool_class::ToolClassPolicy},
    event::{HookEvent, HookResponse},
};
use uuid::Uuid;

pub struct HookPreparationOwner;

impl HookPreparationOwner {
    pub fn new(
        _pool: &Pool,
        _rows: &HookRows<'_>,
        _hub_machine: Uuid,
        _project: PassProject,
    ) -> Self {
        Self
    }
}

impl StartupRegistration for HookPreparationOwner {
    fn read_mark<'a>(
        &'a self,
        _key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        unavailable()
    }

    fn register<'a>(
        &'a self,
        _key: StartupKey<'a>,
        _event: &'a HookEvent,
        _mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        unavailable()
    }

    fn delete_mark<'a>(&'a self, _key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        unavailable()
    }
}

impl PreparationOwner for HookPreparationOwner {
    fn select<'a>(
        &'a self,
        _event: &'a HookEvent,
        _scope: EpochScope,
        _how: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        unavailable()
    }

    fn effect<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _scope: EpochScope,
        _session: Option<&'a BoundSession>,
        _effect: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async { Ok(None) })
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
