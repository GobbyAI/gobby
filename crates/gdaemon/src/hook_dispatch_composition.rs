//! Dormant assembly of the owners used by the hook manager.

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    pipeline::{
        DispatchError,
        compaction::CompactionReader,
        health::HealthMonitor,
        ordering::{AdmittedDelivery, HookManager, ResponseObservers, Webhooks},
        project::ProjectReads,
    },
    seams::HookHandlers,
    sessions::{
        activation::DeferredMaterialization, coordinator::SessionCoordinator,
        lookup::TerminalChecks, preparation::PreparationOwner, refs::SessionRefResolver,
    },
};
use gobby_sessions::hook_rows::HookRows;
use gobby_workflows::{
    engine::driver::{PassProject, RuleDriver},
    event::HookResponse,
};
use uuid::Uuid;

use crate::lifecycle::worker_ops::WorkerOps;

/// Owners available to the dormant manager for a scoped delivery.
pub struct HookDispatchComposition<'a> {
    pub pool: &'a Pool,
    pub rows: &'a HookRows<'a>,
    pub coordinator: &'a SessionCoordinator,
    pub hub_machine: Uuid,
    pub project: PassProject,
    pub worker: &'a WorkerOps,
    pub remaining_preparation: &'a dyn PreparationOwner,
    pub terminal: &'a dyn TerminalChecks,
    pub refs: Option<&'a dyn SessionRefResolver>,
    pub project_reads: &'a dyn ProjectReads,
    pub health: &'a dyn HealthMonitor,
    pub transcript: &'a dyn CompactionReader,
    pub deferred: &'a dyn DeferredMaterialization,
    pub handlers: &'a dyn HookHandlers,
    pub rules: &'a dyn RuleDriver,
    pub observers: &'a dyn ResponseObservers,
    pub webhooks: &'a dyn Webhooks,
}

impl HookDispatchComposition<'_> {
    pub fn dispatch<'a>(
        &'a self,
        _manager: &'a mut HookManager,
        _delivery: AdmittedDelivery<'a>,
    ) -> BoxFut<'a, Result<HookResponse, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}

#[cfg(test)]
mod tests;
