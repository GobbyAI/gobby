//! The native steps bound before admission at each lease's start.

mod agent_cleanup;
mod code_index_prune;
mod comms_retention;
pub(crate) mod dream_retention;
mod hook_retention;
mod hourly_isolation;
mod memory_background;
mod model_metadata;
mod oauth_keepalive;
mod observability;
mod pipeline_maintenance;
pub(crate) use pipeline_maintenance::recover_closed_pipeline_children;
mod provider_capabilities;
mod skills_retention;
mod tool_result_cleanup;
mod workflow_audit_retention;

pub(crate) use agent_cleanup::checkout_isolation_active;

use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{TimeDelta, Utc};
use gobby_chat::sweep::StaleUploads;
use gobby_core::family::{ConfigEpoch, FamilyContext};
pub use gobby_core::periodic::NativeContext;
use gobby_core::postgres_pool::Pool;

#[cfg(not(windows))]
use crate::hook_inbox_drain::periodic as hook_inbox;
use crate::periodic::agent_monitor;
use crate::periodic::claim_sweep::{self, CLAIM_SWEEP_CUT, CLAIM_SWEEP_GROUP, CLAIM_SWEEP_STEP};
use crate::periodic::dispatch_mutex_refresh;
use crate::periodic::run_lease::RunLease;
use crate::periodic::run_recovery;
use gobby_codeindex::jobs::native as code_index;

use crate::periodic::registry::{
    AttemptContext, Cadence, CapturedCadence, GroupOrigin, GroupSpec, NativeFuture, NativeOutcome,
    NativeStep, NativeStop, ReadyReceipt, SegmentSpec,
};
use crate::periodic::runtime_rotation::{self, ROTATION_STEP};
use crate::periodic::sweep::{SWEEP_GROUP, SWEEP_STEP, SweepLauncher, SweepStep};
use crate::periodic::unhealthy_agents;
use crate::sessions_jobs;

/// Builds a native step from the lease's context.
pub type Construct = fn(&NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>>;

/// Determines whether the owner's named cut is active in the trusted startup context.
pub type CutPredicate = fn(&str, &NativeContext<'_>) -> bool;

/// The stable cut identity and its owner's activation predicate.
#[derive(Clone, Copy)]
pub struct StepCut {
    pub id: &'static str,
    pub active: CutPredicate,
}

/// The steps staged together before a native binding is published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CohortPolicy {
    /// The explicit complete set of ordered (group, step) keys.
    Members(&'static [(&'static str, &'static str)]),
    /// Every step in the existing worker row.
    AtomicRow,
}

/// One native step: the loop-list step it runs, its group, the family whose activity gates
/// its binding (`None`: no family gate), and whether it binds only on a hub.
#[derive(Clone, Copy)]
pub struct NativeEntry {
    pub step: &'static str,
    pub group: &'static str,
    pub family: Option<&'static str>,
    /// Binds only when the lease is a hub; on a node the step stays unbound, so the worker
    /// keeps it and applies its own hub-only rule.
    pub hub_only: bool,
    /// The group a native owner declares, for a generation-native entry. `None` for an entry
    /// that overlays a step of the existing inventory.
    pub spec: Option<fn() -> GroupSpec>,
    /// Builds the step from the lease's context.
    pub construct: Construct,
    /// Resolves the group's interval and failure retry from each attempt's captured epoch.
    /// `None` keeps the group's fixed or worker-selected cadence.
    pub cadence: Option<CapturedCadence>,
    /// Whether the owner has a ready receipt for the admitted generation. `None` starts the
    /// group for every admitted generation whose slots succeeded.
    pub ready: Option<ReadyReceipt>,
    /// `None` leaves this step an independent binding.
    pub cohort: Option<CohortPolicy>,
    /// The owner's explicit cut, independent of its family backend selection.
    pub cut: Option<StepCut>,
}

impl NativeEntry {
    /// Overlays `step` of the existing row `group`: the row keeps its worker-selected first
    /// due, and the step keeps its ordinal and error rule.
    pub const fn existing(
        group: &'static str,
        step: &'static str,
        family: Option<&'static str>,
        hub_only: bool,
        construct: Construct,
    ) -> Self {
        Self {
            step,
            group,
            family,
            hub_only,
            spec: None,
            construct,
            cadence: None,
            ready: None,
            cohort: None,
            cut: None,
        }
    }

    /// Registers `step` of a group the native owner declares through `spec`.
    pub const fn generation(
        group: &'static str,
        step: &'static str,
        family: Option<&'static str>,
        hub_only: bool,
        spec: fn() -> GroupSpec,
        construct: Construct,
    ) -> Self {
        Self {
            step,
            group,
            family,
            hub_only,
            spec: Some(spec),
            construct,
            cadence: None,
            ready: None,
            cohort: None,
            cut: None,
        }
    }

    /// Times the group from each attempt's captured epoch through `resolve`.
    pub const fn cadence(self, resolve: CapturedCadence) -> Self {
        Self {
            cadence: Some(resolve),
            ..self
        }
    }

    /// Requires the owner's ready receipt for the admitted generation.
    pub const fn ready(self, predicate: ReadyReceipt) -> Self {
        Self {
            ready: Some(predicate),
            ..self
        }
    }

    /// Stage the explicitly named members together.
    pub const fn cohort(self, members: &'static [(&'static str, &'static str)]) -> Self {
        Self {
            cohort: Some(CohortPolicy::Members(members)),
            ..self
        }
    }

    /// Stage the entire existing worker row together.
    pub const fn atomic_row(self) -> Self {
        Self {
            cohort: Some(CohortPolicy::AtomicRow),
            ..self
        }
    }

    /// Declares the stable cut and its owner's activation predicate.
    pub const fn cut(self, id: &'static str, active: CutPredicate) -> Self {
        Self {
            cut: Some(StepCut { id, active }),
            ..self
        }
    }
}

fn sweep_step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(SweepStep::new(SweepLauncher::production(
        context.database_url,
        context.fence.cloned(),
    )?)))
}

pub const LOOP_PROGRESS_CLEANUP: &str = "loop-progress-cleanup";

/// The cut the loop list gives the cleanup step and the owned session expiry steps.
const SESSIONS_CUT: &str = "CP-WAVE2-CUT";

struct LoopProgressCleanup(Arc<Pool>);

impl NativeStep for LoopProgressCleanup {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let pool = Arc::clone(&self.0);
        Box::pin(async move {
            let cutoff = Utc::now() - TimeDelta::days(7);
            match gobby_sessions::progress::prune_older_than(&pool, cutoff).await {
                Ok(deleted) => {
                    if deleted > 0 {
                        tracing::info!(deleted, "pruned old loop progress events");
                    }
                    NativeOutcome {
                        ok: true,
                        error: None,
                        next_delay: None,
                        count: None,
                    }
                }
                Err(error) => NativeOutcome {
                    ok: false,
                    error: Some(error.to_string()),
                    next_delay: None,
                    count: None,
                },
            }
        })
    }
}

fn progress_cleanup(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let pool = context
        .family
        .and_then(|family| family.serve_pool())
        .ok_or_else(|| io::Error::other("Sessions serve pool is unavailable"))?;
    Ok(Arc::new(LoopProgressCleanup(pool)))
}

/// Accepts only [`SESSIONS_CUT`]. It adds no second switch: the sessions family's Native
/// backend activates the cut.
fn sessions_cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == SESSIONS_CUT
}

pub(super) const DEFINITION_PURGE: &str = "soft-deleted-definition-purge";

/// The cut the loop list gives the purge step.
const DEFINITION_PURGE_CUT: &str = "CP-WAVE1-CUT";

/// Accepts only [`DEFINITION_PURGE_CUT`]. It adds no second switch: the templates family's
/// Native backend activates the cut.
fn definition_purge_cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == DEFINITION_PURGE_CUT
}

fn definition_purge(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("Templates retention requires a lease fence"))?;
    let pool = context
        .family
        .and_then(|family| family.serve_pool())
        .ok_or_else(|| io::Error::other("Templates retention requires the shared serve pool"))?;
    let lease = RunLease::new(pool, fence).ok_or_else(|| {
        io::Error::other("Templates retention pool does not match the lease fence")
    })?;
    Ok(Arc::new(DefinitionPurge(lease)))
}

struct DefinitionPurge(RunLease);

impl NativeStep for DefinitionPurge {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let lease = self.0.clone();
        Box::pin(self.0.clone().run(async move {
            let mut failures = Vec::new();
            gobby_templates::retention::purge_expired(lease.pool(), |kind, error| {
                let error = anyhow::Error::from(error);
                tracing::error!(target: "gobby.templates", %kind, error = %format_args!("{error:#}"), "Failed to purge soft-deleted definitions");
                failures.push(format!("{kind}: {error}"));
            })
            .await;
            let error = (!failures.is_empty()).then(|| {
                format!("soft-deleted definition purge failed: {}", failures.join("; "))
            });
            NativeOutcome {
                ok: error.is_none(),
                error,
                next_delay: None,
                count: None,
            }
        }))
    }
}

const CHAT_ATTACHMENT_GROUP: &str = "chat-attachment-cleanup";
const CHAT_ATTACHMENT_SWEEP: &str = "chat-attachment-sweep";

/// The cut the loop list gives the sweep step.
const CHAT_ATTACHMENT_CUT: &str = "CP-WAVE3-CUT";

/// Accepts only [`CHAT_ATTACHMENT_CUT`]. It adds no second switch: the chat family's Native
/// backend activates the cut.
fn chat_attachment_cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == CHAT_ATTACHMENT_CUT
}

/// The configured interval of each attempt's epoch, for the captured-cadence metadata; a
/// failed pass waits the same interval.
fn chat_attachment_cadence(epoch: &ConfigEpoch) -> (Duration, Option<Duration>) {
    (gobby_chat::sweep::interval(epoch), None)
}

/// Each attempt's configured transcript-processing interval; a failed pass waits the same.
fn transcript_processing_cadence(epoch: &ConfigEpoch) -> (Duration, Option<Duration>) {
    (gobby_sessions::processing_host::interval(epoch), None)
}

fn chat_attachment_sweep(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("the family context is unavailable"))?;
    let share = crate::native_pools::lease_pool_share(family.budget());
    let pool = crate::native_pools::build_set(context.database_url, false, context.fence, share)
        .map_err(io::Error::other)?
        .active;
    if context.fence.is_none() {
        pool.revoke_fence();
    }
    Ok(Arc::new(ChatAttachmentSweep {
        sweep: Arc::new(StaleUploads::new(Arc::new(pool), family)),
        family: family.clone(),
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

struct ChatAttachmentSweep {
    sweep: Arc<StaleUploads>,
    family: FamilyContext,
    clock: fn() -> SystemTime,
}

impl NativeStep for ChatAttachmentSweep {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    /// Retention, the age anchor and the next delay come from the attempt's capture; without
    /// one, from the family's epoch and the lease's clock at the pass's entry. The pass
    /// reports that epoch's interval after success and failure alike, so the configured delay
    /// holds whether or not the lease captures attempts.
    fn run_attempt(&self, stop: NativeStop, context: Option<&AttemptContext>) -> NativeFuture {
        let (epoch, anchor) = context.map_or_else(
            || (self.family.config_epoch(), (self.clock)()),
            |context| (context.epoch.clone(), context.utc_anchor),
        );
        let sweep = Arc::clone(&self.sweep);
        Box::pin(async move {
            let next_delay = Some(gobby_chat::sweep::interval(&epoch));
            let cutoff = gobby_chat::sweep::cutoff(&epoch, anchor);
            match sweep.sweep(cutoff, &stop).await {
                Ok(removed) => {
                    if removed > 0 {
                        tracing::info!(removed, "removed stale unbound chat attachments");
                    }
                    NativeOutcome {
                        ok: true,
                        error: None,
                        next_delay,
                        count: None,
                    }
                }
                Err(error) => NativeOutcome {
                    ok: false,
                    error: Some(error.to_string()),
                    next_delay,
                    count: None,
                },
            }
        })
    }
}

/// One owned session expiry step: hub-only, on the sessions cut, in the expiry cohort.
const fn expiry(construct: Construct, step: &'static str) -> NativeEntry {
    NativeEntry::existing("session-expire", step, Some("sessions"), true, construct)
        .cut(SESSIONS_CUT, sessions_cut_active)
        .cohort(sessions_jobs::EXPIRY_COHORT)
}

const COMPACT_WORKFLOW_PRUNE: &str = "compact-workflow-prune";
const PIPELINES_CUT: &str = "CP-WAVE4-CUT";

fn pipelines_cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == PIPELINES_CUT
}

fn compact_workflow_prune(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("Compact workflow prune requires a lease fence"))?;
    let pool = context
        .family
        .and_then(|family| family.serve_pool())
        .ok_or_else(|| io::Error::other("Compact workflow prune requires the shared serve pool"))?;
    let lease = RunLease::new(pool, fence).ok_or_else(|| {
        io::Error::other("Compact workflow prune pool does not match the lease fence")
    })?;
    Ok(Arc::new(CompactWorkflowPrune(lease)))
}

struct CompactWorkflowPrune(RunLease);

impl NativeStep for CompactWorkflowPrune {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let lease = self.0.clone();
        Box::pin(self.0.clone().run(async move {
            let result = gobby_pipelines::maintenance::prune_stale_compact_workflow_instances(
                lease.pool(),
                None,
            )
            .await;
            let error = match result {
                Ok(count) => {
                    if count > 0 {
                        tracing::info!(
                            target: "gobby.workflows",
                            count,
                            "pruned stale compact workflow instances"
                        );
                    }
                    None
                }
                Err(error) => Some(format!("compact workflow instance prune failed: {error}")),
            };
            NativeOutcome {
                ok: error.is_none(),
                error,
                next_delay: None,
                count: None,
            }
        }))
    }
}

/// Every native step that overlays a step of the loop inventory, in the order they bind.
pub static NATIVE_STEPS: &[NativeEntry] = &[
    oauth_keepalive::ENTRY,
    NativeEntry::existing(SWEEP_GROUP, SWEEP_STEP, None, false, sweep_step),
    observability::TOOL_CLEANUP,
    observability::ARCHIVE,
    observability::SPANS,
    observability::OBSERVATIONS,
    observability::SNAPSHOT,
    observability::RESOURCES,
    tool_result_cleanup::ENTRY,
    NativeEntry::existing(
        agent_monitor::GROUP,
        unhealthy_agents::STEP,
        Some("agents"),
        false,
        unhealthy_agents::step,
    )
    .cut(unhealthy_agents::CUT, unhealthy_agents::cut_active),
    dispatch_mutex_refresh::ENTRY,
    NativeEntry::existing(
        agent_monitor::GROUP,
        run_recovery::RUN_RECOVERY_STEP,
        Some(claim_sweep::RUN_RECOVERY_FAMILY),
        false,
        run_recovery::step,
    )
    .cut(claim_sweep::RUN_RECOVERY_CUT, run_recovery::cut_active),
    NativeEntry::existing(
        agent_monitor::GROUP,
        ROTATION_STEP,
        Some("runtime"),
        false,
        runtime_rotation::step,
    )
    .cut(runtime_rotation::ROTATION_CUT, runtime_rotation::cut_active),
    NativeEntry::existing(
        CLAIM_SWEEP_GROUP,
        CLAIM_SWEEP_STEP,
        Some("tasks"),
        true,
        claim_sweep::step,
    )
    .cut(CLAIM_SWEEP_CUT, claim_sweep::cut_active),
    NativeEntry::existing(
        workflow_audit_retention::GROUP,
        workflow_audit_retention::STEP,
        Some("hooks"),
        true,
        workflow_audit_retention::step,
    )
    .cut(hook_retention::CUT, hook_retention::cut_active),
    NativeEntry::existing(
        LOOP_PROGRESS_CLEANUP,
        LOOP_PROGRESS_CLEANUP,
        Some("sessions"),
        true,
        progress_cleanup,
    )
    .cut(SESSIONS_CUT, sessions_cut_active),
    expiry(sessions_jobs::idle_inactive, "idle-inactive-sessions"),
    expiry(sessions_jobs::orphaned_handoffs, "expire-orphaned-handoffs"),
    NativeEntry::existing(
        "session-expire",
        COMPACT_WORKFLOW_PRUNE,
        Some("pipelines"),
        true,
        compact_workflow_prune,
    )
    .cut(PIPELINES_CUT, pipelines_cut_active),
    expiry(sessions_jobs::stale_sessions, "expire-stale-sessions"),
    NativeEntry::existing(
        "session-expire",
        hook_retention::RETIRE_HOOK_EFFECTS,
        Some("hooks"),
        true,
        hook_retention::retire_effects,
    )
    .cut(hook_retention::CUT, hook_retention::cut_active),
    NativeEntry::existing(
        "session-expire",
        hook_retention::PRUNE_STARTUP_MARKS,
        Some("hooks"),
        true,
        hook_retention::startup_marks,
    )
    .cut(hook_retention::CUT, hook_retention::cut_active),
    NativeEntry::existing(
        "session-expire",
        hook_retention::PRUNE_THREAD_HOSTS,
        Some("hooks"),
        true,
        hook_retention::thread_hosts,
    )
    .cut(hook_retention::CUT, hook_retention::cut_active),
    expiry(sessions_jobs::empty_sessions, "expire-empty-sessions"),
    expiry(sessions_jobs::prune_empty, "prune-empty-sessions"),
    NativeEntry::existing(
        dream_retention::GROUP,
        dream_retention::PURGE,
        Some(dream_retention::FAMILY),
        true,
        dream_retention::purge,
    )
    .cohort(dream_retention::COHORT)
    .cut(dream_retention::CUT, dream_retention::cut_active),
    NativeEntry::existing(
        dream_retention::GROUP,
        dream_retention::PRUNE,
        Some(dream_retention::FAMILY),
        true,
        dream_retention::prune,
    )
    .cohort(dream_retention::COHORT)
    .cut(dream_retention::CUT, dream_retention::cut_active),
    NativeEntry::existing(
        memory_background::RECONCILE,
        memory_background::RECONCILE,
        Some(dream_retention::FAMILY),
        true,
        memory_background::reconcile,
    )
    .cut(dream_retention::CUT, dream_retention::cut_active),
    NativeEntry::existing(
        "session-kg",
        memory_background::GRAPH_QUEUE,
        Some(dream_retention::FAMILY),
        true,
        memory_background::graph_queue,
    )
    .cut(dream_retention::CUT, dream_retention::cut_active),
    NativeEntry::existing(
        "session-expire",
        DEFINITION_PURGE,
        Some(gobby_templates::ROUTE_FAMILY),
        true,
        definition_purge,
    )
    .cut(DEFINITION_PURGE_CUT, definition_purge_cut_active),
    NativeEntry::existing(
        skills_retention::STEP,
        skills_retention::STEP,
        Some("skills"),
        true,
        skills_retention::step,
    )
    .cut(skills_retention::CUT, skills_retention::cut_active),
    NativeEntry::existing(
        "session-process",
        "transcript-processing",
        Some("sessions"),
        true,
        sessions_jobs::transcript_processing,
    )
    .cadence(transcript_processing_cadence)
    .cut(SESSIONS_CUT, sessions_cut_active),
    NativeEntry::existing(
        CHAT_ATTACHMENT_GROUP,
        CHAT_ATTACHMENT_SWEEP,
        Some("chat"),
        true,
        chat_attachment_sweep,
    )
    .cadence(chat_attachment_cadence)
    .cut(CHAT_ATTACHMENT_CUT, chat_attachment_cut_active),
    NativeEntry::existing(
        hook_retention::RECEIPT_RETENTION,
        hook_retention::RECEIPT_RETENTION,
        Some("hooks"),
        true,
        hook_retention::receipt_retention,
    )
    .cut(hook_retention::CUT, hook_retention::cut_active),
    #[cfg(not(windows))]
    NativeEntry::existing(
        hook_inbox::DRAIN,
        hook_inbox::DRAIN,
        Some("hooks"),
        true,
        hook_inbox::drain,
    )
    .atomic_row()
    .cadence(hook_inbox::cadence)
    .cut(hook_retention::CUT, hook_retention::cut_active),
    #[cfg(not(windows))]
    NativeEntry::existing(
        hook_inbox::DRAIN,
        hook_inbox::PRUNE,
        Some("hooks"),
        true,
        hook_inbox::prune,
    )
    .atomic_row()
    .cut(hook_retention::CUT, hook_retention::cut_active),
    #[cfg(not(windows))]
    NativeEntry::existing(
        hook_inbox::QUARANTINE,
        hook_inbox::QUARANTINE,
        Some("hooks"),
        false,
        hook_inbox::quarantine,
    )
    .cut(hook_retention::CUT, hook_retention::cut_active),
    NativeEntry::existing(
        comms_retention::GROUP,
        comms_retention::MESSAGES,
        Some(comms_retention::FAMILY),
        true,
        comms_retention::messages,
    )
    .cohort(comms_retention::COHORT)
    .cut(comms_retention::CUT, comms_retention::cut_active),
    NativeEntry::existing(
        comms_retention::GROUP,
        comms_retention::ATTACHMENT_FILES,
        Some(comms_retention::FAMILY),
        true,
        comms_retention::attachment_files,
    )
    .cohort(comms_retention::COHORT)
    .cut(comms_retention::CUT, comms_retention::cut_active),
    NativeEntry::existing(
        agent_cleanup::ZOMBIES,
        agent_cleanup::ZOMBIES,
        Some("agents"),
        true,
        agent_cleanup::zombies,
    )
    .cut(agent_cleanup::CUT, |_, _| checkout_isolation_active()),
    NativeEntry::existing(
        comms_retention::GROUP,
        agent_cleanup::MAILBOX_RETENTION,
        Some("agents"),
        true,
        agent_cleanup::mailbox_retention,
    )
    .cut(agent_cleanup::CUT, |_, _| checkout_isolation_active()),
    #[cfg(unix)]
    NativeEntry::existing(
        "session-expire",
        agent_cleanup::PROMPTS,
        Some("agents"),
        false,
        agent_cleanup::prompts,
    )
    .cut(agent_cleanup::CUT, |_, _| checkout_isolation_active()),
    NativeEntry::existing(
        model_metadata::GROUP,
        model_metadata::FETCH,
        Some("ai"),
        true,
        model_metadata::refresh,
    )
    .atomic_row()
    .cut(model_metadata::CUT, model_metadata::cut_active),
    NativeEntry::existing(
        model_metadata::GROUP,
        model_metadata::REPLACE,
        Some("ai"),
        true,
        model_metadata::completion,
    )
    .atomic_row()
    .cut(model_metadata::CUT, model_metadata::cut_active),
    NativeEntry::existing(
        model_metadata::GROUP,
        model_metadata::AUDIT,
        Some("ai"),
        true,
        model_metadata::completion,
    )
    .atomic_row()
    .cut(model_metadata::CUT, model_metadata::cut_active),
    hourly_isolation::entry(
        hourly_isolation::EXPIRED_WORKTREES,
        hourly_isolation::worktrees,
    ),
    hourly_isolation::entry(hourly_isolation::EXPIRED_CLONES, hourly_isolation::clones),
    hourly_isolation::entry(hourly_isolation::REMOTE_EXPIRY, hourly_isolation::remote),
    hourly_isolation::entry(hourly_isolation::MISSING_RECORDS, hourly_isolation::missing),
    hourly_isolation::entry(hourly_isolation::RECONCILE, hourly_isolation::reconcile),
    NativeEntry::existing(
        provider_capabilities::STEP,
        provider_capabilities::STEP,
        Some("ai"),
        true,
        provider_capabilities::step,
    )
    .cut(
        provider_capabilities::CUT,
        provider_capabilities::cut_active,
    ),
    NativeEntry::existing(
        code_index::MAINTENANCE_GROUP,
        code_index::MAINTENANCE_STEP,
        Some(code_index::FAMILY),
        true,
        code_index::maintenance_step,
    )
    .cut(code_index::CUT, code_index::cut_active),
    NativeEntry::existing(
        pipeline_maintenance::APPROVAL_EXPIRY,
        pipeline_maintenance::APPROVAL_EXPIRY,
        Some("pipelines"),
        true,
        pipeline_maintenance::expiry_step,
    )
    .cut(PIPELINES_CUT, pipelines_cut_active),
    NativeEntry::existing(
        "system-automation",
        pipeline_maintenance::PIPELINE_MAINTENANCE,
        Some("pipelines"),
        true,
        pipeline_maintenance::heartbeat_step,
    )
    .cut(PIPELINES_CUT, pipelines_cut_active),
];

/// Every native step whose group no row of the loop inventory holds: each entry declares its
/// own generation group. They bind after [`NATIVE_STEPS`], in this order.
pub static GENERATION_STEPS: &[NativeEntry] = &[
    NativeEntry::generation(
        code_index::SYNC_GROUP,
        code_index::SYNC_STEP,
        Some(code_index::FAMILY),
        false,
        code_index_sync_group,
        code_index::sync_step,
    )
    .cut(code_index::CUT, code_index::cut_active),
    NativeEntry::generation(
        code_index::TRIGGER_GROUP,
        code_index::TRIGGER_STEP,
        Some(code_index::FAMILY),
        true,
        code_index_trigger_group,
        code_index::trigger_step,
    )
    .cut(code_index::CUT, code_index::cut_active),
    code_index_prune::ENTRY,
    crate::nodes::remote_reconcile_job::ENTRY,
];

/// Every registered native step: [`NATIVE_STEPS`], then [`GENERATION_STEPS`].
pub fn registered() -> impl Iterator<Item = &'static NativeEntry> {
    NATIVE_STEPS.iter().chain(GENERATION_STEPS)
}

/// The sync worker's own group: Python's daemon task (runner_startup_code_index.py:143-160)
/// polled every `code_index.sync_worker_interval_seconds` (default 5 s); each pass reports
/// the configured interval as its next delay.
fn code_index_sync_group() -> GroupSpec {
    code_index_group(code_index::SYNC_GROUP, code_index::SYNC_STEP, false)
}

/// The edit trigger's own group. Python's trigger ran on the daemon's event loop, and the hub
/// indexes through its own disk, so only the hub runs it. It starts due batches every 5 s.
fn code_index_trigger_group() -> GroupSpec {
    code_index_group(code_index::TRIGGER_GROUP, code_index::TRIGGER_STEP, true)
}

/// A code-index group of one step that runs at start and then every 5 s.
fn code_index_group(group: &str, step: &str, hub_only: bool) -> GroupSpec {
    GroupSpec {
        group: group.to_owned(),
        origin: GroupOrigin::GenerationNative,
        segments: vec![SegmentSpec::Native {
            step: step.to_owned(),
            skip_rest_on_error: false,
            error_scope: "pass".to_owned(),
        }],
        slots: Vec::new(),
        node_slots: None,
        hub_only,
        iteration_timeout: None,
        cadence: Cadence {
            first_run: Duration::ZERO,
            next: Duration::from_secs(5),
        },
    }
}

#[cfg(test)]
mod agent_cleanup_tests;
#[cfg(test)]
mod compact_workflow_prune_tests {
    use std::path::Path;

    use super::{COMPACT_WORKFLOW_PRUNE, NATIVE_STEPS, NativeContext};
    use crate::periodic::registry::SegmentSpec;
    use crate::periodic::steps::groups;

    #[test]
    fn compact_prune_overlays_the_worker_slot_only_with_an_admitted_lease() {
        let registrations: Vec<_> = NATIVE_STEPS
            .iter()
            .filter(|entry| entry.step == COMPACT_WORKFLOW_PRUNE)
            .collect();
        let [entry] = registrations.as_slice() else {
            panic!("expected one compact workflow prune registration");
        };
        assert_eq!(entry.group, "session-expire");
        assert_eq!(entry.family, Some("pipelines"));
        assert!(entry.hub_only);
        assert!(entry.spec.is_none());
        assert_eq!(entry.cut.as_ref().unwrap().id, "CP-WAVE4-CUT");

        let group = groups()
            .into_iter()
            .find(|row| row.group == entry.group)
            .unwrap();
        let Some(SegmentSpec::Python { steps }) = group.segments.first() else {
            panic!("expected the incumbent Python expiry segment");
        };
        assert!(steps.windows(3).any(|steps| {
            steps
                == [
                    "expire-orphaned-handoffs",
                    COMPACT_WORKFLOW_PRUNE,
                    "expired-session-state",
                ]
        }));

        let context = NativeContext {
            database_url: "",
            home: Path::new("/unused"),
            fence: None,
            family: None,
            native_families: None,
            clock: None,
        };
        assert!((entry.construct)(&context).is_err());
    }
}

#[cfg(test)]
mod hourly_isolation_tests;

#[cfg(test)]
mod chat_attachment_cleanup_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use gobby_core::family::ConfigEpoch;
    use serde_json::json;

    use super::{NATIVE_STEPS, NativeEntry};
    use crate::periodic::registry::{GroupOrigin, SegmentSpec};
    use crate::periodic::steps::groups;

    const GROUP: &str = "chat-attachment-cleanup";
    const STEP: &str = "chat-attachment-sweep";

    fn registrations() -> impl Iterator<Item = &'static NativeEntry> {
        NATIVE_STEPS.iter().filter(|entry| entry.step == STEP)
    }

    #[test]
    fn registers_the_chat_sweep_once_for_its_cut() {
        let entries: Vec<_> = registrations()
            .map(|entry| {
                let cut = entry.cut.as_ref().map(|cut| cut.id);
                (entry.group, entry.family, cut)
            })
            .collect();

        assert_eq!(entries, [(GROUP, Some("chat"), Some("CP-WAVE3-CUT"))]);
    }

    #[test]
    fn reads_the_sweep_delay_from_each_captured_config_epoch() {
        let cadence = registrations().find_map(|entry| entry.cadence);
        let epoch = |revision, minutes| ConfigEpoch {
            revision,
            active_values: Arc::new(serde_json::Map::from_iter([(
                "chat.attachment_gc_interval_minutes".into(),
                json!(minutes),
            )])),
        };
        let first = epoch(1, 7);
        let later = epoch(2, 19);

        assert_eq!(
            cadence.map(|delay| (delay(&first), delay(&later), delay(&first))),
            Some((
                (Duration::from_secs(7 * 60), None),
                (Duration::from_secs(19 * 60), None),
                (Duration::from_secs(7 * 60), None),
            ))
        );
        assert_eq!(
            cadence.map(|delay| delay(&ConfigEpoch::unpublished())),
            Some((Duration::from_secs(60 * 60), None))
        );
    }

    #[test]
    fn overlays_the_single_hub_worker_step() {
        let rows: Vec<_> = groups()
            .into_iter()
            .filter(|row| row.group == GROUP)
            .collect();
        let [row] = rows.as_slice() else {
            panic!("expected one worker row, got {}", rows.len());
        };
        assert_eq!(row.origin, GroupOrigin::WorkerRow);
        assert!(row.hub_only);
        assert_eq!(row.cadence.first_run, Duration::ZERO);
        assert_eq!(
            row.segments,
            [SegmentSpec::Python {
                steps: vec![STEP.to_owned()],
            }]
        );

        let overlays: Vec<_> = registrations()
            .map(|entry| (entry.hub_only, entry.spec.is_none()))
            .collect();
        assert_eq!(overlays, [(true, true)]);
    }
}

#[cfg(test)]
mod capability_refresh_tests {
    use super::registered;
    use crate::periodic::registry::SegmentSpec;
    use crate::periodic::steps::groups;
    use std::time::Duration;

    #[test]
    fn capability_refresh_takes_the_existing_worker_slot_at_the_ai_cut() {
        const STEP: &str = "provider-capability-refresh";
        let worker_groups = groups();
        let worker = worker_groups
            .iter()
            .find(|group| group.group == STEP)
            .expect("worker schedules capability refresh before the AI cut");
        assert_eq!(worker.cadence.first_run, Duration::ZERO);
        assert!(worker.hub_only);
        assert_eq!(
            worker.segments,
            [SegmentSpec::Python {
                steps: vec![STEP.to_owned()],
            }]
        );

        let overlay: Vec<_> = registered().filter(|entry| entry.step == STEP).collect();
        let [native] = overlay.as_slice() else {
            panic!(
                "expected one native capability refresh owner, got {}",
                overlay.len()
            );
        };
        assert_eq!(native.group, worker.group);
        assert!(
            native.spec.is_none(),
            "the overlay must reuse the worker cadence"
        );
        assert!(native.hub_only);
        assert_eq!(native.family, Some("ai"));
        assert_eq!(native.cut.as_ref().map(|cut| cut.id), Some("CP-WAVE1-CUT"));
    }
}

#[cfg(test)]
mod pipeline_maintenance_tests;
