//! Family ownership declarations for the worker lifecycle.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::recovery_step::RecoverySlot;
use gobby_cron::jobs::CODE_INDEX_PRUNE_HANDLER;
use gobby_sessions::processor::Processor;

use super::recovery::RECOVERY_ORDER;
use super::service_inventory::{
    LIFESPAN_START_ORDER, LifespanEntry, SERVICE_START_ORDER, StartEntry,
};
use crate::agent_tools::coordination_wait::WaitsOwner;
use crate::hook_handoff_delivery::ProductionHandoff;
use crate::mcp::registry_hook::ServeMemory;
use crate::periodic::{GroupSpec, SegmentSpec, natives, steps};

/// A unit of worker work that a native family can replace.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum OwnerKey {
    Start(StartEntry),
    Lifespan(LifespanEntry),
    Recovery(RecoverySlot),
    PeriodicStep(&'static str),
    CronHandler(&'static str),
}

/// Evidence produced during a single worker attempt.
#[derive(Debug)]
pub(crate) struct OwnerProof {
    pub(crate) generation: u64,
    pub(crate) keys: HashSet<OwnerKey>,
}

impl OwnerProof {
    pub(crate) fn proves(&self, generation: u64, key: OwnerKey) -> bool {
        self.generation == generation && self.keys.contains(&key)
    }
}

/// One cut's atomic claim on the keys it replaces.
pub struct OwnerRow {
    pub keys: &'static [OwnerKey],
    pub family: &'static str,
    pub cut: fn(&FamilyContext) -> bool,
}

/// The startup expiry of `pending_interactions`: the worker's lifespan expiry and the R3
/// pre-spawn slot. One owner claims both or neither.
const PENDING_INTERACTION: &[OwnerKey] = &[
    OwnerKey::Lifespan(LifespanEntry::PendingInteractionExpire),
    OwnerKey::Recovery(RecoverySlot::PendingInteractionExpire),
];

/// Production claims are contributed by the cuts that transfer ownership.
pub const OWNER_TABLE: &[OwnerRow] = &[
    OwnerRow {
        keys: &[OwnerKey::Start(StartEntry::McpConnections)],
        family: "mcp-operations",
        cut: crate::mcp::runtime::external_owner,
    },
    OwnerRow {
        keys: &[OwnerKey::PeriodicStep(natives::MCP_OAUTH_KEEPALIVE_STEP)],
        family: "mcp-operations",
        cut: crate::mcp::runtime::external_owner,
    },
    // The terminal-host cut activates the native monitor once the worker retires it.
    OwnerRow {
        keys: &[crate::session_liveness::OWNER],
        family: gobby_terminals::FAMILY_NAME,
        cut: crate::session_liveness::owner_cut,
    },
    // The family's backend is the activation gate. Reserve the whole cohort
    // even on a degraded start so the worker cannot take over part of it.
    OwnerRow {
        keys: &[
            OwnerKey::Recovery(RecoverySlot::CronScheduler),
            OwnerKey::PeriodicStep("check-due-jobs"),
            OwnerKey::PeriodicStep("run-history-cleanup"),
        ],
        family: "cron",
        cut: crate::cron_runtime::scheduler_cut,
    },
    OwnerRow {
        keys: &[OwnerKey::CronHandler(crate::cron_runtime::NIGHTLY_HANDLER)],
        family: "cron",
        cut: crate::cron_runtime::nightly_cut,
    },
    OwnerRow {
        keys: &[OwnerKey::CronHandler(
            crate::cron_runtime::WORKSPACE_HANDLER,
        )],
        family: "cron",
        cut: crate::cron_runtime::scheduler_cut,
    },
    OwnerRow {
        keys: &[OwnerKey::Start(StartEntry::MessageProcessor)],
        family: "hooks",
        cut: |ctx| {
            matches!(
                ctx.extension::<ProcessorOwner>().as_deref(),
                Some(ProcessorOwner::Native(_))
            )
        },
    },
    // Only a processor composed with the native terminal owner registers this step.
    OwnerRow {
        keys: &[OwnerKey::Recovery(RecoverySlot::DeadHandoffResume)],
        family: "hooks",
        cut: |ctx| {
            matches!(
                ctx.extension::<ProcessorOwner>().as_deref(),
                Some(ProcessorOwner::Native(_))
            ) && ctx.extension::<ProductionHandoff>().is_some()
        },
    },
    OwnerRow {
        keys: &[OwnerKey::Start(StartEntry::CoordinationWaits)],
        family: "agents",
        cut: |ctx| {
            matches!(
                ctx.extension::<WaitsOwner>().as_deref(),
                Some(WaitsOwner::Native)
            )
        },
    },
    OwnerRow {
        keys: &[
            OwnerKey::PeriodicStep(crate::periodic::natives::dream_retention::PURGE),
            OwnerKey::PeriodicStep(crate::periodic::natives::dream_retention::PRUNE),
        ],
        family: crate::periodic::natives::dream_retention::FAMILY,
        cut: crate::periodic::natives::dream_retention::owner_cut_active,
    },
    #[cfg(unix)]
    OwnerRow {
        keys: &[OwnerKey::CronHandler(
            crate::cron_runtime::memory_dream::HANDLER,
        )],
        family: "cron",
        cut: |ctx| dream_reconcile_cut(ctx) && crate::cron_runtime::scheduler_cut(ctx),
    },
    // Native Memory HTTP reserves dream reconciliation for its request gate.
    OwnerRow {
        keys: &[OwnerKey::Recovery(RecoverySlot::MemoryDreamReconcile)],
        family: "memory",
        cut: dream_reconcile_cut,
    },
    OwnerRow {
        keys: &[OwnerKey::Recovery(
            RecoverySlot::CompletionSubscriberRecovery,
        )],
        family: "agents",
        cut: crate::completion_delivery::native::cut_active,
    },
    // Dormant (#27256): the worker reaps orphaned runners and leftover sandbox roots until the
    // agents cut activates the registered native step.
    OwnerRow {
        keys: &[OwnerKey::Recovery(RecoverySlot::SandboxReaping)],
        family: "agents",
        cut: |_| false,
    },
    OwnerRow {
        keys: &[OwnerKey::Recovery(RecoverySlot::WorktreeDeleteRecovery)],
        family: crate::checkout_recovery::FAMILY,
        cut: crate::checkout_recovery::cut_active,
    },
    OwnerRow {
        keys: &[OwnerKey::Recovery(RecoverySlot::PipelineRecovery)],
        family: crate::pipeline_host::recovery::FAMILY,
        cut: crate::pipeline_host::recovery::cut_active,
    },
    OwnerRow {
        keys: &[
            OwnerKey::Recovery(RecoverySlot::AgentRunReconciliation),
            OwnerKey::Recovery(RecoverySlot::RestartSessionReconciliation),
        ],
        family: "agents",
        cut: crate::wake_host::restart_reconciliation_cut,
    },
    // The web-chat start (#27031). Dormant: CP-WAVE3-CUT activates it, after #26936(b) registers
    // the native step; an active cut without that registration fails the slot (D-27031-2).
    OwnerRow {
        keys: PENDING_INTERACTION,
        family: "chat",
        cut: pending_interaction_cut,
    },
    OwnerRow {
        keys: &[
            OwnerKey::Start(StartEntry::CodeIndexBm25),
            OwnerKey::Start(StartEntry::CodeIndexTasks),
        ],
        family: gobby_codeindex::jobs::native::FAMILY,
        cut: |ctx| {
            ctx.extension::<crate::serve::bm25_startup::StartupRepair>()
                .is_some()
        },
    },
    OwnerRow {
        keys: &[
            OwnerKey::Recovery(RecoverySlot::HookInboxDrain),
            OwnerKey::Recovery(RecoverySlot::HookBarrierClassification),
        ],
        family: "hooks",
        cut: hook_inbox_cut,
    },
    OwnerRow {
        keys: &[
            OwnerKey::PeriodicStep("hook-inbox-drain"),
            OwnerKey::PeriodicStep("hook-inbox-prune"),
        ],
        family: "hooks",
        cut: hook_inbox_cut,
    },
    OwnerRow {
        keys: &[OwnerKey::PeriodicStep(
            crate::hook_inbox_drain::periodic::QUARANTINE,
        )],
        family: "hooks",
        cut: hook_inbox_cut,
    },
    OwnerRow {
        keys: &[OwnerKey::Recovery(RecoverySlot::WakeReplayOpen)],
        family: crate::wake_host::replay::FAMILY,
        cut: crate::wake_host::replay::owner_cut,
    },
    // The Native AI family's activation runs its own endpoint health owner.
    OwnerRow {
        keys: &[OwnerKey::Start(StartEntry::GenerationEndpointHealth)],
        family: "ai",
        cut: |_| true,
    },
];

/// Absence is the worker baseline. Only a successfully started generation owns the cut.
pub(crate) enum ProcessorOwner {
    Native(Arc<Processor>),
    Unavailable(&'static str),
}

/// Whether this serve selected native Memory HTTP.
fn dream_reconcile_cut(ctx: &FamilyContext) -> bool {
    // Tool-only activation also starts the Memory family. Reserve the recovery
    // slot only for its HTTP composition, even if registration failed.
    ctx.extension::<ServeMemory>()
        .is_some_and(|memory| memory.0.serves_native_http())
}

/// CP-WAVE3-CUT has not flipped at this head.
pub(crate) fn pending_interaction_cut(_ctx: &FamilyContext) -> bool {
    false
}

fn hook_inbox_cut(_ctx: &FamilyContext) -> bool {
    !cfg!(windows)
}

/// Failure to resolve the ownership declarations.
#[derive(Debug)]
pub struct OwnerTableError(pub(super) &'static str);

impl fmt::Display for OwnerTableError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid lifecycle owner table: {}", self.0)
    }
}

impl std::error::Error for OwnerTableError {}

#[derive(Clone, Copy)]
pub enum OwnerSelection {
    Legacy,
    Python,
    Native(&'static str),
}

struct ResolvedOwner {
    selection: OwnerSelection,
    cohort: &'static [OwnerKey],
}

/// The process's route owners and the current lease's prune handoff.
#[derive(Default)]
pub struct OwnerSnapshot {
    owners: HashMap<OwnerKey, ResolvedOwner>,
    code_index_prune_handoff: AtomicBool,
}

impl OwnerSnapshot {
    pub fn resolve<S>(
        rows: &[OwnerRow],
        activation: &[ActivationEntry<S>],
        ctx: &FamilyContext,
    ) -> Result<Self, OwnerTableError> {
        let mut snapshot = Self::default();
        for row in rows {
            validate_cohorts(row.keys)?;
            for &key in row.keys {
                validate_key(key)?;
                if snapshot
                    .owners
                    .insert(
                        key,
                        ResolvedOwner {
                            selection: OwnerSelection::Python,
                            cohort: &[],
                        },
                    )
                    .is_some()
                {
                    return Err(OwnerTableError("duplicate key"));
                }
            }
        }
        for row in rows {
            let cut = (row.cut)(ctx);
            if cut
                && activation.iter().any(|entry| {
                    entry.family.name() == row.family && entry.backend == RouteBackend::Native
                })
            {
                for &key in row.keys {
                    snapshot.owners.insert(
                        key,
                        ResolvedOwner {
                            selection: OwnerSelection::Native(row.family),
                            cohort: row.keys,
                        },
                    );
                }
            }
        }
        match ctx.extension::<ProcessorOwner>().as_deref() {
            Some(ProcessorOwner::Unavailable(reason)) => return Err(OwnerTableError(reason)),
            Some(ProcessorOwner::Native(processor))
                if !processor.is_running()
                    || !snapshot.native_owns(OwnerKey::Start(StartEntry::MessageProcessor)) =>
            {
                return Err(OwnerTableError(
                    "native message processor ownership unavailable",
                ));
            }
            _ => {}
        }
        match ctx.extension::<WaitsOwner>().as_deref() {
            Some(WaitsOwner::Unavailable(reason)) => return Err(OwnerTableError(reason)),
            Some(WaitsOwner::Native)
                if !snapshot.native_owns(OwnerKey::Start(StartEntry::CoordinationWaits)) =>
            {
                return Err(OwnerTableError(
                    "native coordination wait ownership unavailable",
                ));
            }
            _ => {}
        }
        Ok(snapshot)
    }

    pub fn selection(&self, key: OwnerKey) -> OwnerSelection {
        self.owners
            .get(&key)
            .map_or(OwnerSelection::Legacy, |owner| owner.selection)
    }

    pub fn native_owns(&self, key: OwnerKey) -> bool {
        matches!(self.selection(key), OwnerSelection::Native(_))
    }

    pub(crate) fn native_cohort(&self, key: OwnerKey) -> &'static [OwnerKey] {
        self.owners.get(&key).map_or(&[], |owner| owner.cohort)
    }

    /// The no-worker authority replaces the evidence of a worker omission only. Periodic
    /// members must have a native binding and recovery members must have actually succeeded.
    pub(crate) fn no_worker_cohort_proven(
        &self,
        step: &'static str,
        succeeded: &BTreeSet<RecoverySlot>,
        periodic_ready: &impl Fn(&str) -> bool,
    ) -> bool {
        self.native_cohort(OwnerKey::PeriodicStep(step))
            .iter()
            .all(|&key| match key {
                OwnerKey::PeriodicStep(member) => periodic_ready(member),
                OwnerKey::Recovery(slot) => succeeded.contains(&slot),
                // Startup and handler ownership needs separate evidence.
                _ => false,
            })
    }

    pub(super) fn startup_proven(
        &self,
        family: &str,
        generation: u64,
        proof: Option<&OwnerProof>,
    ) -> bool {
        self.owners
            .iter()
            .filter(|(key, owner)| {
                matches!(key, OwnerKey::Start(_) | OwnerKey::Lifespan(_))
                    && matches!(owner.selection, OwnerSelection::Native(name) if name == family)
            })
            .all(|(&key, _)| proof.is_some_and(|proof| proof.proves(generation, key)))
    }

    pub(crate) fn periodic_selection(&self, step: &str) -> OwnerSelection {
        self.owners
            .iter()
            .find_map(|(key, owner)| match key {
                OwnerKey::PeriodicStep(id) if *id == step => Some(owner.selection),
                _ => None,
            })
            .unwrap_or(OwnerSelection::Legacy)
    }

    pub(crate) fn mapped_periodic_steps(&self, spec: &GroupSpec) -> Vec<&'static str> {
        let mut mapped: Vec<_> = self
            .owners
            .iter()
            .filter_map(|(key, owner)| {
                let OwnerKey::PeriodicStep(id) = *key else {
                    return None;
                };
                if !matches!(owner.selection, OwnerSelection::Native(_)) {
                    return None;
                }
                let in_spec = spec.segments.iter().any(|segment| match segment {
                    SegmentSpec::Python { steps } => steps.iter().any(|step| step == id),
                    SegmentSpec::Native { step, .. } => step == id,
                });
                (in_spec || crate::cron_runtime::legacy_periodic_step(&spec.group) == Some(id))
                    .then_some(id)
            })
            .collect();
        mapped.sort_unstable();
        mapped
    }

    pub(crate) fn native_cron_handlers(&self) -> Vec<&'static str> {
        let mut handlers: Vec<_> = self
            .owners
            .iter()
            .filter_map(|(key, owner)| match (key, owner.selection) {
                (OwnerKey::CronHandler(handler), OwnerSelection::Native(_)) => Some(*handler),
                _ => None,
            })
            .collect();
        if self.code_index_prune_handoff.load(Ordering::Acquire) {
            handlers.push(CODE_INDEX_PRUNE_HANDLER);
        }
        handlers.sort_unstable();
        handlers
    }

    pub(super) fn set_code_index_prune_handoff(&self, retired: bool) {
        self.code_index_prune_handoff
            .store(retired, Ordering::Release);
    }

    pub(super) fn cron_requires_worker_proof(&self) -> bool {
        self.native_owns(OwnerKey::Recovery(RecoverySlot::CronScheduler))
            || self.owners.iter().any(|(key, owner)| {
                matches!(
                    (key, owner.selection),
                    (OwnerKey::CronHandler(_), OwnerSelection::Native(_))
                )
            })
    }

    pub(super) fn cron_handlers_proven(&self, generation: u64, proof: Option<&OwnerProof>) -> bool {
        if self.code_index_prune_handoff.load(Ordering::Acquire)
            && !proof.is_some_and(|proof| {
                proof.proves(generation, OwnerKey::CronHandler(CODE_INDEX_PRUNE_HANDLER))
            })
        {
            return false;
        }
        // Cron reconciliation precedes schedule admission. Require the handler cohort's
        // startup omissions here, while periodic admission checks the schedule separately.
        self.owners
            .iter()
            .filter(|(key, owner)| {
                matches!(
                    (key, owner.selection),
                    (OwnerKey::CronHandler(_), OwnerSelection::Native(_))
                )
            })
            .flat_map(|(_, owner)| owner.cohort.iter().copied())
            .filter(|key| {
                matches!(
                    key,
                    OwnerKey::Start(_) | OwnerKey::Lifespan(_) | OwnerKey::CronHandler(_)
                )
            })
            .all(|key| proof.is_some_and(|proof| proof.proves(generation, key)))
    }
}

fn validate_key(key: OwnerKey) -> Result<(), OwnerTableError> {
    let known = match key {
        OwnerKey::Start(
            StartEntry::OwnerLoopBindings | StartEntry::HttpServe | StartEntry::StartupReady,
        ) => return Err(OwnerTableError("mandatory worker entry")),
        OwnerKey::Start(start) => SERVICE_START_ORDER.contains(&start),
        OwnerKey::Lifespan(start) => LIFESPAN_START_ORDER.contains(&start),
        OwnerKey::Recovery(slot) if slot.worker_owned() => {
            return Err(OwnerTableError("mandatory worker entry"));
        }
        OwnerKey::Recovery(slot) => RECOVERY_ORDER.iter().any(|entry| entry.slot == slot),
        OwnerKey::PeriodicStep(id) => {
            natives::registered().any(|entry| entry.step == id)
                || steps::groups()
                    .iter()
                    .flat_map(|group| &group.segments)
                    .any(|segment| match segment {
                        SegmentSpec::Python { steps } => steps.iter().any(|step| step == id),
                        SegmentSpec::Native { step, .. } => step == id,
                    })
        }
        OwnerKey::CronHandler(id) => !id.is_empty(),
    };
    if known {
        Ok(())
    } else {
        Err(OwnerTableError("unknown key"))
    }
}

fn validate_cohorts(keys: &[OwnerKey]) -> Result<(), OwnerTableError> {
    const CRON_SCHEDULER: &[OwnerKey] = &[
        OwnerKey::PeriodicStep("check-due-jobs"),
        OwnerKey::PeriodicStep("run-history-cleanup"),
        OwnerKey::Recovery(RecoverySlot::CronScheduler),
    ];
    for cohort in [PENDING_INTERACTION, CRON_SCHEDULER] {
        if cohort.iter().any(|key| keys.contains(key))
            && !cohort.iter().all(|key| keys.contains(key))
        {
            return Err(OwnerTableError("incomplete cohort"));
        }
    }
    if keys.contains(&OwnerKey::Start(StartEntry::CodeIndexBm25))
        && !keys.contains(&OwnerKey::Start(StartEntry::CodeIndexTasks))
    {
        return Err(OwnerTableError("split readiness chain"));
    }
    Ok(())
}
