//! The preparation lane: the remaining preparation owner. Unbound: no extra preparation, as the
//! door does today. Selection and startup registration stay with the session owner, so they
//! are unavailable here.

use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::sessions::coordinator::{StartupKey, StartupMark, StartupRegistration};
use gobby_ingress::sessions::lookup::{BindingRow, BoundSession};
use gobby_ingress::sessions::preparation::{
    PreparationEffect, PreparationOwner, SelectedSession, Selection,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEvent, HookResponse};

use super::LaneHandles;

pub(super) fn bind(_handles: &LaneHandles) -> Arc<dyn PreparationOwner + Send + Sync> {
    Arc::new(NoPreparation)
}

struct NoPreparation;

impl StartupRegistration for NoPreparation {
    fn read_mark<'a>(
        &'a self,
        _key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn register<'a>(
        &'a self,
        _key: StartupKey<'a>,
        _event: &'a HookEvent,
        _mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn delete_mark<'a>(&'a self, _key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}

impl PreparationOwner for NoPreparation {
    fn select<'a>(
        &'a self,
        _event: &'a HookEvent,
        _scope: EpochScope,
        _how: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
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
        Box::pin(async { Ok(()) })
    }

    fn tool_classes<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        Box::pin(async { Ok(ToolClassPolicy::default()) })
    }
}
