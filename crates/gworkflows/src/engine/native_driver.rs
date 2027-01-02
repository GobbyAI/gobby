//! The native rule driver: one pass per hook event, serialized per session, bounded by the
//! caller's deadline, with session variables loaded and merged through a store.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::PassError;
use super::compiled::{CompiledRuleSource, CompiledRules, rule_functions};
use super::driver::{
    AdmissionRelease, BlockingBudget, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot,
    PassProject, RuleDriver, SessionBinding, StopAnalysisHost,
};
use super::eval_context::{ProjectRecord, ReleaseBounds, RuleConfig};
use super::external_commands::RunCommandScope;
use super::lifecycle::tool_identity;
use super::mcp_injection_cache::InlineMcp;
pub use super::pass::PassMode;
use super::pass::{
    BlockGate, CheckoutHelpers, GATE_HEADER, LoopScope, Outcome, PassDriver, PassInput,
    PassObservations, PassOutcome,
};
use super::receipt_effects::StepTransitionNotice;
use super::tool_class::ToolClassPolicy;
use super::{CleanLedgerRelease, FactReads};
use crate::condition::HelperError;
use crate::condition::helpers::paths::PathHost;
use crate::condition::helpers::sessions::HelperQueries;
use crate::condition::rule_queries::{AgentDefinitions, TaskQueries};
use crate::definitions::RuleTriggerEvent;
use crate::event::{HookEvent, HookEventType, SessionSource};
use crate::matching::selectors::Selection;
use crate::seams::{CheckoutReads, LocalCheckout, NodeCheckoutBackend};
use crate::templates::Templates;

mod base_merge;
mod base_merge_authority;
mod command_scope;
mod evaluation;
use evaluation::block_survives;
pub use evaluation::{RuleAuditBatch, SuppressionAudit};
mod hub_store;
mod ownership;
mod path_host;
mod prepared_event;
mod project;
mod project_path;
use project_path::DeliveryNode;
mod release_bounds;
mod root_cache;
mod rule_helpers;
mod stop;

pub use hub_store::{HubDriverStore, OwnedHubDriverStore};
use prepared_event::{checkout_git, checkout_output, checkout_revision, prepare_event};
pub use rule_helpers::{InlineMcpDelivery, RuleHelpers};

/// The private event metadata key a successful pass leaves the project path it resolved under,
/// for the hook door's queued rule calls, which read and remove it.
pub const RESOLVED_PROJECT_PATH: &str = "_resolved_project_path";

/// What a lifecycle sees of one admitted event.
pub struct LifecycleContext<'a> {
    pub event: &'a HookEvent,
    pub session_id: Option<Uuid>,
    pub project: PassProject,
    pub tool_classes: &'a ToolClassPolicy,
    pub variables: &'a Map<String, Value>,
    pub can_rewrite_input: bool,
    pub supports_model_context: bool,
    pub is_spawned_agent: bool,
    pub deadline: Instant,
    /// Driver-set from the original input; the post-rewrite recheck never carries it.
    pub base_merge_write: bool,
    /// Driver-set from the original input; the post-rewrite replay keeps it only when the
    /// rewrite put the command launcher before that command and changed nothing else.
    pub base_merge_git_step: bool,
    pub config: RuleConfig,
}

/// The host half of the before-tool ownership facts, bound to one admitted delivery.
pub struct OwnershipHost<'a> {
    pub reads: &'a dyn FactReads,
    /// The checkout path git checks run against (hooks.py:491-497). None or empty computes
    /// neither fact.
    pub project_path: Option<String>,
    /// `effective_tool_cwd(event.cwd, data)` (task_claim_state.py:25-42).
    pub tool_cwd: Option<String>,
}

/// Why clean-ledger releases were not applied. Each is logged and the event continues, as
/// Python passes over OperationalError and PoolTimeout (commit_guard.py:749-754).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseError {
    /// The release transaction failed in the database.
    Database,
    /// The pool, a release bound or the delivery deadline ran out before the release committed.
    TimedOut,
}

/// A deferred snapshot of queued step notices for an admitted delivery.
pub type StepNoticeRead = BoxFut<'static, Result<Vec<StepTransitionNotice>, DriverError>>;

/// One rule pass for exactly one trigger.
pub trait PassRunner: Send {
    /// Defer reading queued notices until eager persistence succeeds.
    fn defer_step_notice(&mut self, _pending: StepNoticeRead, _immediate: Option<String>) {}

    /// Read a merge HEAD from the admitted checkout for passive commit observation.
    fn authored_merge_head(&mut self, _cwd: &Path) -> Option<String> {
        None
    }

    /// Lend the delivery's checkout helpers to the step check.
    fn checkout(&mut self) -> Option<&mut dyn CheckoutHelpers> {
        None
    }

    /// Whether the delivery came from a node's checkout. A runner that cannot tell answers yes,
    /// so its proxy hooks leave the command unchanged.
    fn node_origin(&mut self) -> bool {
        true
    }

    /// Read the admitted project.
    fn project(&mut self) -> BoxFut<'_, Result<Option<ProjectRecord>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    fn task_commits(&mut self, _task: Uuid) -> BoxFut<'_, Result<Option<bool>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    /// Hear of an agent, step or proxy refusal, with the event data and variables it was made on.
    fn refused(
        &mut self,
        _rule_name: &'static str,
        _data: &Map<String, Value>,
        _variables: &Map<String, Value>,
    ) {
    }

    /// Lend the host half of the before-tool ownership facts (hooks.py:586-620). None leaves
    /// both facts unknown.
    fn ownership(&mut self) -> BoxFut<'_, Option<OwnershipHost<'_>>> {
        Box::pin(async { None })
    }

    /// Lend the opt-in Stop analyzer for this delivery.
    fn stop_analysis_host(&self) -> Option<StopAnalysisHost<'_>> {
        None
    }

    /// Lend the delivery's fact reads and its admitted project path, None when empty, on any
    /// event and without resolving a checkout path. None when the caller lent no reads.
    fn fact_reads(&self) -> Option<(&dyn FactReads, Option<&str>)> {
        None
    }

    /// Lend the host's inline MCP port, whose late results an allowed hook with model context
    /// delivers. None when no port is bound.
    fn inline_mcp(&self) -> Option<&dyn InlineMcp> {
        None
    }

    /// The fact reads and admitted project path for the after-tool ledger reconcile, lent only
    /// when the driver loaded the session's variables (hooks.py:721). None skips it.
    fn reconcile_reads(&self) -> Option<(&dyn FactReads, &str)> {
        None
    }

    /// Reread the session's stored variables after a clean-ledger release.
    fn reload_variables(
        &mut self,
        _session_id: Uuid,
    ) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        Box::pin(async { Err(DriverError::SeamUnavailable) })
    }

    /// Apply verified clean-ledger releases for this delivery.
    fn release_clean_ledger<'a>(
        &'a mut self,
        _releases: &'a [CleanLedgerRelease],
    ) -> BoxFut<'a, Result<(), ReleaseError>> {
        Box::pin(async { Ok(()) })
    }

    /// The gates of the before-tool retry-limit lane ([`PassMode::RetryLimit`]). None by default.
    fn retry_limit<'a>(
        &'a mut self,
        _triggers: &'a [RuleTriggerEvent],
        _data: &'a Map<String, Value>,
        _variables: &'a Map<String, Value>,
        _facts: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<Vec<BlockGate>, DriverError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn evaluate<'a>(
        &'a mut self,
        triggers: &'a [RuleTriggerEvent],
        data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
        facts: &'a Map<String, Value>,
        mode: PassMode,
    ) -> BoxFut<'a, Result<PassOutcome, DriverError>>;
}

/// The event lifecycle around the pass; every constructor names one, with no default.
pub trait DriverLifecycle: Send + Sync {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>>;

    /// Whether the lifecycle runs the agent and step tool enforcement seam on a tool event.
    fn enforces_tools(&self) -> bool {
        false
    }

    /// The declared name of the skill a claimed task needing TDD adds, from the lifecycle's
    /// observer reads; None when it declares none.
    fn tdd_skill(&self) -> Option<String> {
        None
    }
}

/// The claim inputs of one merge (hooks.py:849-851): the task id a claim observer saw, and
/// whether the event reconciles claims through the projection (state_manager.py:562-567).
/// `tdd_skill` is the declared name the extra-skill refresh adds (task_claim_projection.py:96).
/// `inherited_active_task_id` is a predecessor's selection (:77-83), which only a successor
/// handoff supplies; event merges carry None.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimMerge {
    pub reconcile: bool,
    pub observed_claim_task_id: Option<String>,
    pub tdd_skill: Option<String>,
    pub inherited_active_task_id: Option<String>,
    /// The admitted session row the merge rechecks under its locks.
    pub binding: Option<SessionBinding>,
    /// Write nothing when the stored claims already match and there are no changes.
    pub keep_matching: bool,
    /// The cutoff of a bounded merge: no attempt starts and nothing is written after it.
    pub deadline: Option<Instant>,
}

/// One persisted rule block. The telemetry record carries only the verdict metadata.
pub struct BlockAuditRow<'a> {
    pub rule_name: &'a str,
    pub condition: Option<&'a Value>,
    pub reason: &'a str,
}

/// Session variables and audit rows for the driver.
pub trait DriverStore: Send + Sync {
    /// The main checkout of the task registered at `checkout_root` on the machine `origin`
    /// admits, only for a session whose definition grants the merge. Its checked-out branch is
    /// the one a base merge may bring in. `None` when any of this is unproven.
    fn base_merge_checkout<'a>(
        &'a self,
        _session_id: Uuid,
        _project_id: Uuid,
        _checkout_root: &'a Path,
        _origin: EpochScope,
    ) -> BoxFut<'a, Option<PathBuf>> {
        Box::pin(async { None })
    }

    /// Read `project`'s checkout rows on the machine `origin` admits: this hub's own for a
    /// local delivery, the node's for a remote one. `overlay` names the worktree root whose
    /// registered spelling is wanted. A missing row answers `None`.
    fn checkout_roots<'a>(
        &'a self,
        _origin: EpochScope,
        _project_id: Uuid,
        _overlay: Option<&'a str>,
    ) -> BoxFut<'a, Result<CheckoutRoots, DriverError>> {
        Box::pin(async { Ok(CheckoutRoots::default()) })
    }

    /// Read a project's name and this machine's checkout root.
    fn project(&self, _project_id: Uuid) -> BoxFut<'_, Result<Option<ProjectRecord>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    /// Verify the task belongs to the admitted project before reading its linked commits.
    /// A missing task or project mismatch returns `None`.
    fn target_task_commit_presence(
        &self,
        _project_id: Uuid,
        _task_id: Uuid,
    ) -> BoxFut<'_, Result<Option<bool>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    /// Apply clean-ledger releases (commit_guard.py:731-754): every owner is tried under
    /// `bounds` cut to the time left before `deadline`, and the first store error is answered
    /// after the last.
    fn release_clean_ledger<'a>(
        &'a self,
        _releases: &'a [CleanLedgerRelease],
        _bounds: ReleaseBounds,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<(), ReleaseError>> {
        Box::pin(async { Ok(()) })
    }

    fn load(&self, session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>>;
    /// Store that the session's variable defaults are loaded (hooks.py:471).
    fn mark_defaults_loaded(&self, _session_id: Uuid) -> BoxFut<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
    fn merge<'a>(
        &'a self,
        session_id: Uuid,
        changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>>;
    /// Never fails the pass: a failed write is the store's to report.
    fn audit<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()>;
    /// Record the independent allow audit for suppressed turn-end gates.
    fn audit_suppression<'a>(
        &'a self,
        _session_id: Uuid,
        _step: &'a str,
        _tool_name: &'a str,
        _rule_name: &'a str,
        _reason: &'a str,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    /// Record the audits and real-rule metrics from one admitted delivery.
    fn audit_rules<'a>(&'a self, batch: RuleAuditBatch<'a>) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let Some(session) = batch.session_id else {
                return;
            };
            for suppression in batch.suppressions {
                self.audit_suppression(
                    session,
                    &suppression.step,
                    batch.suppression_tool,
                    suppression.rule_name,
                    &suppression.reason,
                )
                .await;
            }
            if !batch.blocks.is_empty() {
                self.audit(session, batch.step, batch.tool, batch.blocks)
                    .await;
            }
        })
    }
}

/// Opens a separate mutable definition reader for each pass.
pub type DefinitionReads = Arc<dyn Fn() -> Box<dyn AgentDefinitions + Send> + Send + Sync>;

/// One project's registered checkout rows on the admitted machine (project_checkouts.py:363-423).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckoutRoots {
    /// The primary checkout row's root (`require_root`).
    pub primary: Option<String>,
    /// The registered worktree or clone spelling matching the named overlay
    /// (`_registered_operation_overlay`).
    pub overlay: Option<String>,
}

type OpenNodeCheckout = Box<dyn Fn() -> Box<dyn NodeCheckoutBackend + Send> + Send + Sync>;
type ReadRuleConfig = Box<dyn Fn() -> RuleConfig + Send + Sync>;
type OpenInlineMcp = Box<dyn Fn(InlineMcpDelivery) -> Option<Box<dyn InlineMcp>> + Send + Sync>;

pub struct NativeRuleDriver<S, T> {
    pass: Arc<PassDriver>,
    source: S,
    store: T,
    definitions: DefinitionReads,
    lifecycle: Arc<dyn DriverLifecycle>,
    open_node_checkout: Option<OpenNodeCheckout>,
    open_inline_mcp: Option<OpenInlineMcp>,
    command_host: Option<command_scope::CommandHost>,
    rule_config: ReadRuleConfig,
    roots: Mutex<root_cache::RootCache>,
    sessions: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
    counts: Mutex<OutcomeSnapshot>,
}

impl<S: CompiledRuleSource, T: DriverStore> NativeRuleDriver<S, T> {
    pub fn new(
        source: S,
        store: T,
        definitions: DefinitionReads,
        lifecycle: Arc<dyn DriverLifecycle>,
    ) -> Self {
        Self {
            pass: Arc::new(PassDriver::new(CompiledRules::new(
                Arc::new(rule_functions),
                Arc::new(Templates::new()),
            ))),
            source,
            store,
            definitions,
            lifecycle,
            open_node_checkout: None,
            open_inline_mcp: None,
            command_host: None,
            rule_config: Box::new(RuleConfig::default),
            roots: Mutex::default(),
            sessions: Mutex::default(),
            counts: Mutex::default(),
        }
    }

    /// The driver's own pass, for a caller that evaluates the installed rules outside an event.
    pub fn pass(&self) -> Arc<PassDriver> {
        Arc::clone(&self.pass)
    }

    /// Bind the factory for one remote delivery's node checkout reads.
    /// The factory prepares a reader without doing I/O.
    pub fn with_node_checkout(
        mut self,
        open: impl Fn() -> Box<dyn NodeCheckoutBackend + Send> + Send + Sync + 'static,
    ) -> Self {
        self.open_node_checkout = Some(Box::new(open));
        self
    }

    /// Bind the reader of the active rule config. Each event reads it once.
    pub fn with_rule_config(
        mut self,
        read: impl Fn() -> RuleConfig + Send + Sync + 'static,
    ) -> Self {
        self.rule_config = Box::new(read);
        self
    }

    /// The session's FIFO slot. Slots nobody holds or awaits are dropped here.
    fn slot(&self, session_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        let mut sessions = lock(&self.sessions);
        sessions.retain(|_, slot| Arc::strong_count(slot) > 1);
        sessions.entry(session_id).or_default().clone()
    }

    async fn admitted(
        &self,
        input: DriverInput<'_>,
        stop_analysis: Option<StopAnalysisHost<'_>>,
        path_host: Option<&PathHost>,
        budget: Option<&BlockingBudget>,
    ) -> Result<DriverOutcome, DriverError> {
        let DriverInput {
            event,
            supports_model_context,
            session_id,
            session_binding,
            project,
            checkout_origin,
            tool_classes,
            deadline,
            admission,
            ownership,
            session_queries,
            task_queries,
        } = input;
        // Dropped with this future: on completion, error, the caller's deadline or cancel.
        let _release = Release(admission);
        // Only this pass publishes the resolved path: one already in the event is dropped
        // before any rule, receipt or log sees it.
        let live = event;
        live.metadata.remove(RESOLVED_PROJECT_PATH);
        let event: &HookEvent = live;
        let started = Instant::now();
        // Same-session FIFO: tokio's mutex queues waiters in order; the guard drops on cancel.
        let slot = session_id.map(|id| self.slot(id));
        let waiting = Instant::now();
        let _held = match &slot {
            // Past the hook's cutoff, if any, its client would run the tool unanswered.
            Some(slot) => Some(
                FenceCapture::cut(slot.lock())
                    .await
                    .map_err(|_| DriverError::DeadlineExceeded)?,
            ),
            None => None,
        };
        if let Some(budget) = budget {
            // hooks.py:306-313: the wait for the session's turn spends none of the budget.
            budget.extend(waiting.elapsed());
        }
        // hooks.py:385-412: a timeout re-raises on every event; otherwise stop refuses, and any
        // other event continues on empty variables with no merge (:838). Documented difference: a
        // tool decision refuses too, because empty variables would skip the session's rules.
        let (snapshot, loaded) = match session_id {
            Some(id) => match self.store.load(id).await {
                Ok(variables) => (variables, true),
                Err(DriverError::DeadlineExceeded) => return Err(DriverError::DeadlineExceeded),
                Err(_)
                    if matches!(
                        event.event_type,
                        HookEventType::Stop
                            | HookEventType::BeforeTool
                            | HookEventType::PermissionRequest
                    ) =>
                {
                    return Err(DriverError::StopLoadFailure);
                }
                Err(_) => (Map::new(), false),
            },
            None => (Map::new(), true),
        };
        let stored = session_id.filter(|_| loaded);
        let snapshot = evaluation::with_defaults_marker(&self.store, stored, snapshot).await?;
        // core.py:539-584: named sessions require the agent and step tool enforcement seam
        // before running a tool. A lifecycle without it refuses before reading the definition.
        if event.event_type == HookEventType::BeforeTool
            && !self.lifecycle.enforces_tools()
            && snapshot
                .get("_agent_type")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty())
        {
            return Err(DriverError::SeamUnavailable);
        }
        let can_rewrite_input = event.source == SessionSource::Claude;
        let is_spawned_agent = python_truthy(snapshot.get("is_spawned_agent"));
        let config = (self.rule_config)();
        if let Some(budget) = budget {
            budget.reserve(config.blocking_call_reserve);
        }
        let local_checkout = LocalCheckout::default();
        let mut node_checkout = DeliveryNode(match checkout_origin {
            EpochScope::Local => None,
            EpochScope::Remote(_) => self.open_node_checkout.as_ref().map(|open| open()),
        });
        let root = project_path::worktree_root(
            &self.roots,
            config.checkout_root_cache_max_entries,
            &mut node_checkout,
            checkout_origin,
            event,
            deadline,
        )
        .await;
        let mut checkout = CheckoutReads::new(
            checkout_origin,
            event.cwd.as_deref().unwrap_or_default(),
            &local_checkout,
            &mut node_checkout,
        );
        let resolved_path = project_path::resolve(
            &self.store,
            &mut checkout,
            checkout_origin,
            project,
            root,
            event.cwd.as_deref(),
        )
        .await?;
        let inline_path = resolved_path.helper.clone();
        let published = resolved_path.helper.clone();
        let project_path = resolved_path.helper.clone();
        let commands = self.command_host.as_ref().and_then(|host| {
            Some(host.scope(
                event,
                session_id,
                budget?.instant(deadline),
                resolved_path.command_checkout?,
            ))
        });
        let prepared = prepare_event(
            &mut checkout,
            event,
            session_id,
            can_rewrite_input,
            resolved_path.helper,
        )?;
        let admitted_checkout = ownership.as_ref().map(|given| given.project_path.clone());
        let paths = path_host
            .and_then(|host| path_host::DeliveryPaths::lend(host, admitted_checkout, &mut checkout))
            .map(|paths| paths.written_by(event));
        let ownership = ownership.map(|given| ownership::LentOwnership::new(given, &prepared));
        let (mut base_merge_write, mut base_merge_git_step) = (false, false);
        if let (Some(session_id), PassProject::Project(project_id)) = (session_id, project)
            && loaded
        {
            let merger = base_merge::Merger {
                session_id,
                project_id,
                origin: checkout_origin,
            };
            base_merge_write = base_merge::conflicted_write(
                &self.store,
                &mut checkout,
                &prepared,
                merger,
                deadline,
            )
            .await
            .is_some();
            base_merge_git_step = base_merge::git_step(
                &self.store,
                &mut checkout,
                &prepared,
                &event.data,
                merger,
                deadline,
            )
            .await
            .is_some();
        }
        let context = LifecycleContext {
            event: &prepared,
            session_id,
            project,
            tool_classes,
            variables: &snapshot,
            can_rewrite_input,
            supports_model_context,
            is_spawned_agent,
            deadline,
            base_merge_write,
            base_merge_git_step,
            config,
        };
        let mut runner = Runner {
            driver: self,
            hook_type: event.event_type.as_str(),
            session_source: event.source.as_str(),
            event: &prepared,
            metadata: &prepared.metadata,
            classes: tool_classes,
            project,
            checkout,
            deadline,
            is_spawned_agent,
            can_rewrite_input,
            aggregate_blocks: config.aggregate_blocks,
            observations: PassObservations::default(),
            gates: Vec::new(),
            blocked_tool: String::new(),
            audit_step: None,
            refused_rule: None,
            step_notice: None,
            ownership,
            stop_analysis,
            path_host: paths,
            session_queries: session_queries
                .map(|queries| queries as &mut (dyn HelperQueries + Send)),
            task_queries: task_queries.map(|queries| queries as &mut (dyn TaskQueries + Send)),
            project_path,
            release_bounds: config.release_bounds,
            variables_loaded: loaded,
            inline_mcp: self.open_inline_mcp.as_ref().and_then(|open| {
                open(InlineMcpDelivery {
                    session_id,
                    binding: session_binding.clone(),
                    project,
                    checkout_origin,
                    deadline: budget.map_or(deadline, |budget| budget.instant(deadline)),
                    prompt: event
                        .data
                        .get("prompt")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    project_path: inline_path,
                })
            }),
            commands,
        };
        let mut outcome = self.lifecycle.run(context, &mut runner).await?;
        let wire = event.event_type.as_str();
        let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        runner
            .record_rule_audits(
                &mut outcome,
                event,
                session_id,
                latency_ms,
                &snapshot,
                budget.map_or(deadline, |budget| budget.instant(deadline)),
            )
            .await;
        // hooks.py:827-843: persist keys new or changed against the snapshot, never staged ones.
        let staged: Vec<String> = match &outcome.staged_effects.session_variables {
            Some(Value::Object(updates)) => updates.keys().cloned().collect(),
            _ => Vec::new(),
        };
        // A failed load persists nothing (hooks.py:838), so nothing is reported or merged.
        outcome.eager_changes.retain(|key, value| {
            loaded && !staged.contains(key) && snapshot.get(key) != Some(value)
        });
        if let Some(id) = session_id
            && !outcome.eager_changes.is_empty()
        {
            let claims = ClaimMerge {
                reconcile: matches!(
                    event.event_type,
                    HookEventType::SessionStart | HookEventType::AfterAgent | HookEventType::Stop
                ),
                observed_claim_task_id: outcome.observed_claim_task_id.clone(),
                tdd_skill: self.lifecycle.tdd_skill(),
                inherited_active_task_id: None,
                binding: session_binding,
                keep_matching: false,
                deadline: None,
            };
            let saved = self.store.merge(id, &outcome.eager_changes, &claims).await;
            block_survives(&outcome, saved)?;
        }
        if let Some((pending, immediate)) = runner.step_notice {
            let pending = if loaded {
                block_survives(&outcome, pending.await)?
            } else {
                Vec::new()
            };
            let notices = outcome
                .staged_effects
                .step_notice_context(session_id, pending, immediate);
            outcome.response.add_context(notices, true);
        }
        let mut counts = lock(&self.counts);
        let entry = counts.entry(wire.to_owned()).or_default();
        match outcome.outcome {
            Outcome::ZeroMatch => entry.zero_match += 1,
            Outcome::MatchedAllow => entry.matched_allow += 1,
            Outcome::Mutating => entry.mutating += 1,
            Outcome::Block => entry.block += 1,
        }
        drop(counts);
        if let Some(path) = published {
            live.metadata
                .insert(RESOLVED_PROJECT_PATH.to_owned(), Value::String(path));
        }
        Ok(outcome)
    }
}

/// Releases admission once, on completion, error, deadline or drop.
struct Release<'a>(&'a mut dyn AdmissionRelease);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl<S: CompiledRuleSource, T: DriverStore> RuleDriver for NativeRuleDriver<S, T> {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.evaluate_within(input, None)
    }

    fn evaluate_within<'a>(
        &'a self,
        input: DriverInput<'a>,
        budget: Option<&'a BlockingBudget>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.evaluate_delivery(input, None, None, budget)
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        lock(&self.counts).clone()
    }

    fn installed_pass(&self) -> Option<Arc<PassDriver>> {
        Some(self.pass())
    }
}

struct Runner<'d, S, T> {
    driver: &'d NativeRuleDriver<S, T>,
    /// The hook's own event type, which every rule of the pass reads (evaluation.py:580).
    hook_type: &'static str,
    /// The admitting adapter's session source (`HookEvent.source`), read as `source`.
    session_source: &'static str,
    event: &'d HookEvent,
    metadata: &'d Map<String, Value>,
    classes: &'d ToolClassPolicy,
    project: PassProject,
    checkout: CheckoutReads<'d, DeliveryNode>,
    deadline: Instant,
    is_spawned_agent: bool,
    can_rewrite_input: bool,
    aggregate_blocks: bool,
    observations: PassObservations,
    gates: Vec<BlockGate>,
    blocked_tool: String,
    /// The step at the full pass, or at a refusal.
    audit_step: Option<Value>,
    /// The agent or step check that refused the call.
    refused_rule: Option<&'static str>,
    step_notice: Option<(StepNoticeRead, Option<String>)>,
    /// The delivery's ownership reads, when its caller supplied them.
    ownership: Option<ownership::LentOwnership<'d>>,
    stop_analysis: Option<StopAnalysisHost<'d>>,
    path_host: Option<path_host::DeliveryPaths>,
    /// The delivery's session reads, when its caller supplied them.
    session_queries: Option<&'d mut (dyn HelperQueries + Send)>,
    /// The delivery's task reads, when its caller supplied them.
    task_queries: Option<&'d mut (dyn TaskQueries + Send)>,
    /// The checkout path this driver resolved, which every pass reads as `project_path`.
    project_path: Option<String>,
    /// The configured release bounds, cut to the deadline before each owner's release.
    release_bounds: ReleaseBounds,
    /// The session's variables loaded; a degraded load reconciles nothing (hooks.py:721).
    variables_loaded: bool,
    /// The delivery's own port, which its passes and its late delivery share.
    inline_mcp: Option<Box<dyn InlineMcp>>,
    commands: Option<RunCommandScope>,
}

impl<S: CompiledRuleSource, T: DriverStore> PassRunner for Runner<'_, S, T> {
    fn inline_mcp(&self) -> Option<&dyn InlineMcp> {
        self.inline_mcp.as_deref()
    }

    fn stop_analysis_host(&self) -> Option<StopAnalysisHost<'_>> {
        self.stop_analysis
    }

    fn fact_reads(&self) -> Option<(&dyn FactReads, Option<&str>)> {
        self.ownership.as_ref().map(ownership::LentOwnership::reads)
    }

    fn reconcile_reads(&self) -> Option<(&dyn FactReads, &str)> {
        match self.fact_reads() {
            Some((reads, Some(path))) if self.variables_loaded => Some((reads, path)),
            _ => None,
        }
    }

    fn reload_variables(
        &mut self,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        self.driver.store.load(session_id)
    }

    fn defer_step_notice(&mut self, pending: StepNoticeRead, immediate: Option<String>) {
        self.step_notice = Some((pending, immediate));
    }

    fn ownership(&mut self) -> BoxFut<'_, Option<OwnershipHost<'_>>> {
        let checkout = &mut self.checkout;
        let host = self.ownership.as_ref().map(|lent| lent.host(checkout));
        Box::pin(async move { host })
    }

    fn authored_merge_head(&mut self, cwd: &Path) -> Option<String> {
        let head = checkout_revision(&mut self.checkout, cwd, "HEAD^{commit}", self.deadline)?;
        // Prove the second parent of the commit actually read, even if HEAD moves.
        checkout_revision(&mut self.checkout, cwd, &format!("{head}^2"), self.deadline)?;
        Some(head)
    }

    fn node_origin(&mut self) -> bool {
        self.checkout.node_origin()
    }

    fn checkout(&mut self) -> Option<&mut dyn CheckoutHelpers> {
        Some(&mut self.checkout)
    }

    fn project(&mut self) -> BoxFut<'_, Result<Option<ProjectRecord>, DriverError>> {
        match self.project {
            PassProject::GlobalOnly => Box::pin(async { Ok(None) }),
            PassProject::Project(id) => self.driver.store.project(id),
        }
    }

    fn task_commits(&mut self, task: Uuid) -> BoxFut<'_, Result<Option<bool>, DriverError>> {
        match self.project {
            PassProject::GlobalOnly => Box::pin(async { Ok(None) }),
            PassProject::Project(id) => self.driver.store.target_task_commit_presence(id, task),
        }
    }

    fn release_clean_ledger<'a>(
        &'a mut self,
        releases: &'a [CleanLedgerRelease],
    ) -> BoxFut<'a, Result<(), ReleaseError>> {
        self.driver
            .store
            .release_clean_ledger(releases, self.release_bounds, self.deadline)
    }

    fn refused(
        &mut self,
        rule_name: &'static str,
        data: &Map<String, Value>,
        variables: &Map<String, Value>,
    ) {
        self.refused_rule = Some(rule_name);
        self.blocked_tool = tool_identity(data);
        self.audit_step = variables.get("current_step").cloned();
    }

    fn evaluate<'a>(
        &'a mut self,
        triggers: &'a [RuleTriggerEvent],
        data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
        facts: &'a Map<String, Value>,
        mode: PassMode,
    ) -> BoxFut<'a, Result<PassOutcome, DriverError>> {
        Box::pin(self.run_pass(triggers, data, variables, facts, mode))
    }

    fn retry_limit<'a>(
        &'a mut self,
        triggers: &'a [RuleTriggerEvent],
        data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
        facts: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<Vec<BlockGate>, DriverError>> {
        Box::pin(async move {
            let lane = self.run_pass(triggers, data, variables, facts, PassMode::RetryLimit);
            Ok(lane.await?.gates)
        })
    }
}

fn block_audit_rows<'a>(gates: &'a [BlockGate], reason: Option<&'a str>) -> Vec<BlockAuditRow<'a>> {
    let mut rows: Vec<_> = gates
        .iter()
        .map(|gate| BlockAuditRow {
            rule_name: &gate.rule_name,
            condition: gate.condition.as_ref(),
            reason: &gate.reason,
        })
        .collect();
    let reason = reason.unwrap_or_default();
    let name = reason
        .strip_prefix(GATE_HEADER)
        .and_then(|text| text.strip_prefix('['))
        .and_then(|text| text.split_once(']'))
        .map(|(name, _)| name)
        .filter(|name| !name.is_empty())
        .unwrap_or("rule-engine-block");
    if !gates.iter().any(|gate| gate.rule_name == name) {
        rows.push(BlockAuditRow {
            rule_name: name,
            condition: None,
            reason,
        });
    }
    rows
}

fn pass_error(error: PassError) -> DriverError {
    match error {
        PassError::DefinitionsUnavailable => DriverError::DefinitionsUnavailable,
        PassError::DeadlineExceeded => DriverError::DeadlineExceeded,
        PassError::InputUnavailable => DriverError::InputUnavailable,
        PassError::TemplateRefused(refusal) => DriverError::TemplateRefused(refusal),
    }
}

/// Python `bool()` over a decoded JSON value; absent is false.
fn python_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn lock<V>(mutex: &Mutex<V>) -> MutexGuard<'_, V> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
