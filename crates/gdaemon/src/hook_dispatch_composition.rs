//! Dormant assembly of the owners used by the hook manager.

mod worktree_create;

pub(crate) use worktree_create::registered_checkout;

use std::{path::Path, sync::Arc, time::Instant};

use gobby_agents::runs::store::HubRuns;
use gobby_core::{
    hook_ledger::EpochScope, mcp::ToolRegistry, postgres_pool::Pool, route_family::BoxFut,
};
use gobby_ingress::{
    handlers::agent::grok_pending::owner::GrokPendingOwner,
    pipeline::{
        DispatchError,
        compaction::{CompactionReader, HookRoute},
        health::HealthMonitor,
        ordering::{
            AdmittedDelivery, DispatchPorts, HookCallerScope, HookManager, ResponseObservers,
            Webhooks,
        },
        project::ProjectReads,
        rules::HookDiscovery,
    },
    receipt_store::HubReceiptPreparation,
    seams::HookHandlers,
    sessions::{
        activation::DeferredMaterialization,
        coordinator::{LiveTranscript, SessionCoordinator, TranscriptRegistration},
        lookup::TerminalChecks,
        preparation::{CoordinatedPreparation, PreparationOwner},
        refs::{RefResolutionError, RefUsage, SessionRefResolver},
    },
};
use gobby_sessions::{
    hook_rows::{HookList, HookRows},
    ports::AutomaticTerminalRepair,
    processor::Processor,
    refs::{SessionReference, resolve_session_ref, resolve_session_ref_in_project},
};
use gobby_workflows::{
    engine::driver::{
        DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, PassProject, RuleDriver,
    },
    engine::receipt_effects::StagedEffects,
    event::{HookEvent, HookEventType, HookResponse},
};
use uuid::Uuid;

use crate::{
    codex_thread_seat::ThreadSeat,
    front_door::hook_runtime::policy::{SessionActivation, reconcile_ahead},
    hook_activation_reconcile::{
        ActivationReconcile, AgentRunRecovery, DefaultAgentActivation, TerminalPickupBackfill,
    },
    hook_handlers::session_start::terminal_owner::native::ProvenPane,
    hook_preparation::{HookPreparationOwner, SessionStartTranscriptActivation},
    hook_preparation_composition::ComposedPreparationOwner,
    hook_resume_finalize::ManagedResumeOwner,
    lifecycle::worker_ops::WorkerOps,
    mcp::server_inventory::ServerInventory,
};

/// Owners available to the dormant manager for a scoped delivery.
pub struct HookDispatchComposition<'a> {
    pub pool: &'a Pool,
    pub rows: &'a HookRows<'a>,
    pub coordinator: &'a SessionCoordinator,
    pub hub_machine: Uuid,
    pub project: PassProject,
    pub worker: &'a WorkerOps,
    pub remaining_preparation: &'a dyn PreparationOwner,
    /// Trusted directory containing the hook client's durable receipt acknowledgments.
    pub receipt_inbox: Option<&'a Path>,
    pub terminal: &'a dyn TerminalChecks,
    pub refs: Option<&'a dyn SessionRefResolver>,
    pub project_reads: &'a dyn ProjectReads,
    pub health: &'a dyn HealthMonitor,
    pub transcript: &'a dyn CompactionReader,
    pub deferred: &'a dyn DeferredMaterialization,
    pub handlers: &'a dyn HookHandlers,
    pub rules: &'a dyn RuleDriver,
    pub mcp_registry: Option<&'a ToolRegistry>,
    pub observers: &'a dyn ResponseObservers,
    pub webhooks: &'a dyn Webhooks,
}

/// Owner dependencies for explicit opt-in to the dormant dispatcher.
pub struct DormantHookOwners<'a> {
    pub processor: &'a Processor,
    pub activity_pulse: &'a gobby_sessions::activity_pulse::ActivityPulse,
    pub native_bindings: &'a crate::front_door::hook_runtime::observer_host::ComposedObserverReads,
    pub activation: &'a dyn SessionActivation,
    /// The configured, confined transcript folders a stored transcript must open inside.
    pub transcript_folders: &'a gobby_sessions::transcripts::paths::TranscriptFolders,
    #[cfg(test)]
    pub(crate) test_discovery: Option<&'a dyn HookDiscovery>,
}

/// The preparation owners the door's lanes attach to one delivery's dispatch.
pub struct LaneHookOwners<'a> {
    pub route: HookRoute,
    /// The shared transcript processor; `Some` only for a local delivery.
    pub processor: Option<&'a Processor>,
    pub activity_pulse: &'a gobby_sessions::activity_pulse::ActivityPulse,
    /// The configured, confined transcript folders a stored transcript must open inside.
    pub transcript_folders: &'a gobby_sessions::transcripts::paths::TranscriptFolders,
    /// The repair a Codex terminal hook runs on its saved native seat.
    pub automatic_terminal_repair: Option<&'a dyn AutomaticTerminalRepair>,
    /// The pane a local terminal hook binds once its peer is proven to sit in it.
    pub proven_pane: Option<&'a ProvenPane>,
    /// What the claim decided about the TUI of a thread on a shared Codex host.
    pub thread_seat: Option<ThreadSeat>,
}

/// Everything a dispatch attaches to its preparation owner.
struct Attached<'a> {
    owners: LaneHookOwners<'a>,
    native_bindings:
        Option<&'a crate::front_door::hook_runtime::observer_host::ComposedObserverReads>,
    #[cfg(test)]
    test_discovery: Option<&'a dyn HookDiscovery>,
}

impl HookDispatchComposition<'_> {
    pub fn dispatch_with_owners<'a>(
        &'a self,
        manager: &'a HookManager,
        delivery: AdmittedDelivery<'a>,
        owners: DormantHookOwners<'a>,
    ) -> BoxFut<'a, Result<HookResponse, DispatchError>> {
        let attached = Attached {
            owners: LaneHookOwners {
                route: HookRoute::Terminal,
                processor: Some(owners.processor),
                activity_pulse: owners.activity_pulse,
                transcript_folders: owners.transcript_folders,
                automatic_terminal_repair: None,
                proven_pane: None,
                thread_seat: None,
            },
            native_bindings: Some(owners.native_bindings),
            #[cfg(test)]
            test_discovery: owners.test_discovery,
        };
        self.dispatch_inner(
            manager,
            delivery,
            Some(owners.activation),
            Some(attached),
            None,
        )
    }

    /// Dispatch with the door lanes' preparation owners: transcript folders, activity pulse,
    /// machine ingress and, for a local delivery, the transcript processor. The door prepares
    /// the delivery's one receipt itself, so the effects that delivery would have settled under
    /// a receipt come back in `startup_out` ([`HookManager::dispatch_carrying`]).
    pub fn dispatch_with_lane_owners<'a>(
        &'a self,
        manager: &'a HookManager,
        delivery: AdmittedDelivery<'a>,
        owners: LaneHookOwners<'a>,
        startup_out: &'a mut StagedEffects,
    ) -> BoxFut<'a, Result<HookResponse, DispatchError>> {
        let attached = Attached {
            owners,
            native_bindings: None,
            #[cfg(test)]
            test_discovery: None,
        };
        self.dispatch_inner(manager, delivery, None, Some(attached), Some(startup_out))
    }

    #[cfg(test)]
    fn dispatch_with_activation<'a>(
        &'a self,
        manager: &'a HookManager,
        delivery: AdmittedDelivery<'a>,
        activation: &'a dyn SessionActivation,
    ) -> BoxFut<'a, Result<HookResponse, DispatchError>> {
        self.dispatch_inner(manager, delivery, Some(activation), None, None)
    }

    /// Restore transcript registrations for the dormant manager's processor.
    pub async fn initialize(&self, processor: Option<&Processor>) -> usize {
        let registration = processor.map(|processor| HubTranscriptRegistration {
            rows: self.rows,
            machine: self.hub_machine,
            processor,
        });
        let owner = registration
            .as_ref()
            .map(|owner| owner as &dyn TranscriptRegistration);
        self.coordinator
            .initialize(owner, &self.hub_machine.to_string())
            .await
    }

    /// Dispatch through the scoped owners and the caller's rule driver.
    pub fn dispatch<'a>(
        &'a self,
        manager: &'a HookManager,
        delivery: AdmittedDelivery<'a>,
    ) -> BoxFut<'a, Result<HookResponse, DispatchError>> {
        self.dispatch_inner(manager, delivery, None, None, None)
    }

    fn dispatch_inner<'a>(
        &'a self,
        manager: &'a HookManager,
        delivery: AdmittedDelivery<'a>,
        activation: Option<&'a dyn SessionActivation>,
        attached: Option<Attached<'a>>,
        startup_out: Option<&'a mut StagedEffects>,
    ) -> BoxFut<'a, Result<HookResponse, DispatchError>> {
        let before_tool = delivery.event.event_type == HookEventType::BeforeTool;
        let deadline = delivery.deadline;
        let dispatch = async move {
            self.check_explicit_session_scope(delivery.event, delivery.scope, delivery.caller)
                .await?;

            let hub_machine = self.hub_machine.to_string();
            let mut sessions = HookPreparationOwner::new(
                self.pool,
                self.rows,
                self.coordinator,
                self.hub_machine,
                self.project,
            );
            if let Some(attached) = &attached {
                sessions.attach_transcript_folders(attached.owners.transcript_folders);
            }
            let mut owner = ComposedPreparationOwner::new(sessions, self.remaining_preparation)
                .with_receipt_inbox(self.receipt_inbox);
            #[cfg(test)]
            let test_discovery = attached
                .as_ref()
                .and_then(|attached| attached.test_discovery);
            let route = attached
                .as_ref()
                .map_or(HookRoute::Terminal, |attached| attached.owners.route);
            if let Some(attached) = attached {
                owner = owner
                    .with_activity_pulse(attached.owners.activity_pulse)
                    .with_machine_ingress()
                    .with_thread_seat(attached.owners.thread_seat);
                if let Some(processor) = attached.owners.processor {
                    owner = owner.with_processor(processor);
                }
                if let Some(repair) = attached.owners.automatic_terminal_repair {
                    owner = owner.with_automatic_terminal_repair(repair);
                }
                if let Some(pane) = attached.owners.proven_pane {
                    owner = owner.with_proven_pane(pane);
                }
                if let Some(reads) = attached.native_bindings {
                    owner = owner.with_native_binding_reconciliation(reads);
                }
            }
            let managed = ManagedResumeOwner::new(self.pool, &HubRuns, self.worker);
            let hub_refs = HookSessionRefs {
                pool: self.pool,
                project: self.project,
            };
            let refs: &dyn SessionRefResolver = match self.refs {
                Some(refs) => refs,
                None => &hub_refs,
            };
            let sessions = CoordinatedPreparation {
                coordinator: self.coordinator,
                hub_machine: &hub_machine,
                owner: &owner,
                terminal: self.terminal,
                managed: &managed,
                refs: Some(refs),
            };
            let grok = GrokPendingOwner::new(self.pool);
            let project_reads = crate::hook_preparation_reads::PreparationProjectReads {
                rows: self.rows,
                remaining: self.project_reads,
            };
            let activated_rules = activation.map(|owner| ActivationRuleDriver {
                owner,
                rules: self.rules,
                rows: self.rows,
                hub_machine: self.hub_machine,
            });
            let rules: &dyn RuleDriver = match &activated_rules {
                Some(driver) => driver,
                None => self.rules,
            };
            let discovery = self.mcp_registry.map(|registry| ServerInventory {
                pool: self.pool,
                registry,
                worker: None,
            });
            let handlers = worktree_create::WorktreeCreateHandlers {
                inner: self.handlers,
                scope: delivery.scope,
                project: self.project,
                hub_machine: self.hub_machine,
                pool: self.pool,
                deadline,
            };
            let ports = DispatchPorts {
                route,
                project_reads: &project_reads,
                hub_machine: &hub_machine,
                health: self.health,
                transcript: self.transcript,
                sessions: &sessions,
                deferred: self.deferred,
                handlers: &handlers,
                grok: &grok,
                rules,
                discovery: {
                    let discovery = discovery.as_ref().map(|owner| owner as &dyn HookDiscovery);
                    #[cfg(test)]
                    let discovery = test_discovery.or(discovery);
                    discovery
                },
                observers: self.observers,
                webhooks: self.webhooks,
            };
            // Reborrow the delivery for the lifetime of these locally assembled ports.
            let delivery = AdmittedDelivery {
                event: &mut *delivery.event,
                receipt_delivery_id: delivery.receipt_delivery_id,
                scope: delivery.scope,
                caller: delivery.caller,
                received_at: delivery.received_at,
                deadline: delivery.deadline,
                admission: &mut *delivery.admission,
            };
            match startup_out {
                Some(out) => manager.dispatch_carrying(&ports, delivery, out).await,
                None => manager.dispatch(&ports, delivery).await,
            }
        };
        if !before_tool {
            return Box::pin(dispatch);
        }
        Box::pin(async move {
            tokio::time::timeout_at(deadline.into(), dispatch)
                .await
                .unwrap_or(Err(DispatchError::Rule(DriverError::DeadlineExceeded)))
        })
    }

    async fn check_explicit_session_scope(
        &self,
        event: &HookEvent,
        scope: EpochScope,
        caller: Option<HookCallerScope>,
    ) -> Result<(), DispatchError> {
        let Some(HookCallerScope::Project {
            caller_project,
            admitted_project: Some(project),
        }) = caller
        else {
            return Ok(());
        };
        if project != caller_project || self.project != PassProject::Project(project) {
            return Err(DispatchError::CallerScopeRefused);
        }
        let Some(id) = event
            .metadata
            .get("_platform_session_id")
            .and_then(serde_json::Value::as_str)
            .and_then(|id| Uuid::try_parse(id).ok())
        else {
            return Ok(());
        };
        let machine = scope.machine().unwrap_or(self.hub_machine);
        let row = self
            .rows
            .get(id)
            .await
            .map_err(|_| DispatchError::SeamUnavailable)?;
        // Preparation treats a lookup miss as a fallback. An explicit row within
        // the admitted project but on another machine must stop dispatch instead.
        if row.is_some_and(|row| row.project_id == project && row.machine_id != machine) {
            return Err(DispatchError::CallerScopeRefused);
        }
        Ok(())
    }
}

struct HookSessionRefs<'a> {
    pool: &'a Pool,
    project: PassProject,
}

impl SessionRefResolver for HookSessionRefs<'_> {
    fn resolve<'a>(
        &'a self,
        reference: &'a str,
        _project_id: Option<&'a str>,
        usage: RefUsage,
    ) -> BoxFut<'a, Result<String, RefResolutionError>> {
        Box::pin(async move {
            let project = match self.project {
                PassProject::Project(project) => Some(project),
                PassProject::GlobalOnly => None,
            };
            let resolved = self
                .pool
                .transaction(None, async |tx| match usage {
                    RefUsage::Originator => match project {
                        Some(project) => {
                            resolve_session_ref_in_project(tx, reference, project).await
                        }
                        None => Ok(SessionReference::ProjectRequired),
                    },
                    RefUsage::Target => resolve_session_ref(tx, reference, project).await,
                })
                .await
                .map_err(|_| RefResolutionError::Unavailable)?;
            match resolved {
                SessionReference::Found(id) => Ok(id.to_string()),
                _ => Err(RefResolutionError::NotResolved),
            }
        })
    }
}

struct ActivationRuleDriver<'a> {
    owner: &'a dyn SessionActivation,
    rules: &'a dyn RuleDriver,
    rows: &'a HookRows<'a>,
    hub_machine: Uuid,
}

impl RuleDriver for ActivationRuleDriver<'_> {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            if let (Some(session_id), PassProject::Project(project)) =
                (input.session_id, input.project)
            {
                reconcile_ahead(
                    self,
                    input.event,
                    session_id,
                    Some(project),
                    Some(input.checkout_origin),
                    input.deadline,
                )
                .await;
            }
            self.rules.evaluate(input).await
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        self.rules.outcome_snapshot()
    }
}

impl SessionActivation for ActivationRuleDriver<'_> {
    fn reconcile<'a>(
        &'a self,
        event: &'a HookEvent,
        session_id: Uuid,
        project: Option<Uuid>,
        scope: Option<EpochScope>,
        deadline: Instant,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let (Some(project), Some(scope)) = (project, scope) else {
                return Ok(());
            };
            let machine = scope.machine().unwrap_or(self.hub_machine);
            let row = self
                .rows
                .get(session_id)
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            if row.is_some_and(|row| {
                row.machine_id == machine
                    && row.project_id == project
                    && row.source == event.source.as_str()
            }) {
                self.owner
                    .reconcile(event, session_id, Some(project), Some(scope), deadline)
                    .await?;
            }
            Ok(())
        })
    }
}

struct HubTranscriptRegistration<'a> {
    rows: &'a HookRows<'a>,
    machine: Uuid,
    processor: &'a Processor,
}

impl TranscriptRegistration for HubTranscriptRegistration<'_> {
    fn list_live<'a>(
        &'a self,
        statuses: &'a [&'a str],
        limit: usize,
    ) -> BoxFut<'a, Result<Vec<LiveTranscript>, DispatchError>> {
        Box::pin(async move {
            let limit = i64::try_from(limit).map_err(|_| DispatchError::SeamUnavailable)?;
            let rows = self
                .rows
                .list(HookList {
                    statuses: Some(statuses),
                    limit: Some(limit),
                    machine_id: Some(self.machine),
                    ..HookList::default()
                })
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?;
            Ok(rows
                .into_iter()
                .map(|row| LiveTranscript {
                    id: row.id.to_string(),
                    machine_id: Some(row.machine_id.to_string()),
                    path: row.transcript_path,
                    source: Some(row.source),
                })
                .collect())
        })
    }

    fn register_transcript<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            let session =
                Uuid::try_parse(session_id).map_err(|_| DispatchError::SeamUnavailable)?;
            self.processor
                .register(session, Path::new(path), source)
                .await
                .map_err(|_| DispatchError::SeamUnavailable)
        })
    }
}

/// Dormant owners the flip composes; nothing calls them outside tests until activation.
impl HookDispatchComposition<'_> {
    /// The hook manager with the hub's single receipt preparation.
    pub fn receipt_manager(pool: Arc<Pool>) -> HookManager {
        HookManager::default().with_receipt_preparation(Arc::new(HubReceiptPreparation::new(
            pool,
            Arc::new(chrono::Utc::now),
        )))
    }

    /// The SessionStart transcript recheck, then the reconcile body, as one activation.
    /// `transcript` must be built for the same pool and hub machine.
    pub fn session_activation(
        pool: Arc<Pool>,
        hub_machine: Uuid,
        transcript: SessionStartTranscriptActivation,
        runs: Arc<dyn AgentRunRecovery>,
        pickup: Arc<dyn TerminalPickupBackfill>,
        agents: Arc<dyn DefaultAgentActivation>,
    ) -> ActivationReconcile {
        ActivationReconcile::new(
            pool,
            hub_machine,
            Arc::new(transcript),
            runs,
            pickup,
            agents,
        )
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod recorded_corpus;
