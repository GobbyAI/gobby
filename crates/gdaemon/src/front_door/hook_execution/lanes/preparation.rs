//! The preparation lane: what the composed preparation owner leaves to its remainder once the
//! session owner has taken its own effects.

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
use crate::mcp::registry_hook::NativeToolsSlot;

mod terminal;

pub(in crate::front_door::hook_execution) use terminal::LaneTerminal;

pub(super) fn bind(handles: &LaneHandles) -> Arc<dyn PreparationOwner + Send + Sync> {
    Arc::new(LanePreparation {
        tools: NativeToolsSlot::clone(&handles.tools),
    })
}

/// The remainder. Selection and startup registration never reach it: the composed owner
/// routes them to the session owner.
struct LanePreparation {
    tools: NativeToolsSlot,
}

impl StartupRegistration for LanePreparation {
    fn read_mark<'a>(
        &'a self,
        _: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn register<'a>(
        &'a self,
        _: StartupKey<'a>,
        _: &'a HookEvent,
        _: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn delete_mark<'a>(&'a self, _: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}

impl PreparationOwner for LanePreparation {
    fn select<'a>(
        &'a self,
        _: &'a HookEvent,
        _: EpochScope,
        _: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn effect<'a>(
        &'a self,
        _: &'a mut HookEvent,
        _: EpochScope,
        _: Option<&'a BoundSession>,
        _: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }

    fn reconcile<'a>(&'a self, _: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

    fn tool_classes<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        // The served tools slot, the door's own source for tool classes.
        Box::pin(async move { Ok(self.tools.tool_class_policy()) })
    }
}

#[cfg(test)]
#[path = "preparation/tests.rs"]
pub(super) mod tests;
