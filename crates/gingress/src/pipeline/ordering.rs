//! Dormant dispatch boundaries; concrete bindings belong to composition.

use std::time::{Duration, Instant};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::{
    engine::{
        driver::{AdmissionRelease, RuleDriver},
        tool_class::ToolClassPolicy,
    },
    event::{ContextPart, HookEvent, HookResponse},
};
use time::OffsetDateTime;

use super::{
    DispatchError,
    compaction::{CompactionOwnership, CompactionReader},
    health::HealthMonitor,
    project::ProjectReads,
};
use crate::{
    seams::{GrokPendingContext, HookHandlers},
    sessions::activation::DeferredMaterialization,
};

/// The later session-binding pair supplies this ordered preparation port.
pub trait SessionPreparation: Send + Sync {
    fn prepare<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>>;
    fn post_activation<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>>;
    fn reconcile<'a>(&'a self, event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>>;
    fn tool_classes<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>>;
}

pub trait ResponseObservers: Send + Sync {
    fn enrich<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a mut HookResponse,
        workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>>;
    fn broadcast<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>>;
}

pub trait Webhooks: Send + Sync {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>>;
    fn dispatch<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>>;
    fn close(&self, timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>>;
}

pub struct DispatchPorts<'a> {
    pub project_reads: &'a dyn ProjectReads,
    pub hub_machine: &'a str,
    pub health: &'a dyn HealthMonitor,
    pub transcript: &'a dyn CompactionReader,
    pub sessions: &'a dyn SessionPreparation,
    pub deferred: &'a dyn DeferredMaterialization,
    pub handlers: &'a dyn HookHandlers,
    pub grok: &'a dyn GrokPendingContext,
    pub rules: &'a dyn RuleDriver,
    pub observers: &'a dyn ResponseObservers,
    pub webhooks: &'a dyn Webhooks,
}

pub struct AdmittedDelivery<'a> {
    pub event: &'a mut HookEvent,
    pub scope: EpochScope,
    pub received_at: OffsetDateTime,
    pub deadline: Instant,
    pub admission: &'a mut dyn AdmissionRelease,
}

#[derive(Default)]
pub struct HookManager {
    _compaction: CompactionOwnership,
}

impl HookManager {
    pub fn dispatch<'a>(
        &'a mut self,
        _ports: &'a DispatchPorts<'a>,
        _delivery: AdmittedDelivery<'a>,
    ) -> BoxFut<'a, Result<HookResponse, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    pub fn close<'a>(
        &'a self,
        _webhooks: &'a dyn Webhooks,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}
