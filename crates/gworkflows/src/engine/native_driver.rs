//! The native rule driver: one pass per hook event, serialized per session, bounded by the
//! caller's deadline, with session variables loaded and merged through a store.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gobby_core::git_child::GitExit;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::PassError;
use super::compiled::{CompiledRuleSource, CompiledRules, rule_functions};
use super::driver::{
    AdmissionRelease, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, PassProject,
    RuleAuditRecord, RuleDriver, RuleResult, StopAnalysisHost,
};
use super::eval_context::{ProjectRecord, ReleaseBounds, RuleConfig};
use super::lifecycle::tool_identity;
pub use super::pass::PassMode;
use super::pass::{
    AllowEvaluation, BlockGate, CheckoutHelpers, GATE_HEADER, HelperContext, HelperHost, LoopScope,
    Outcome, PassDriver, PassInput, PassOutcome,
};
use super::receipt_effects::StepTransitionNotice;
use super::tool_class::ToolClassPolicy;
use super::{CleanLedgerRelease, FactReads};
use crate::condition::helpers::sessions::HelperQueries;
use crate::condition::helpers::{call_argument_helper, has_argument_helper};
use crate::condition::rule_queries::AgentDefinitions;
use crate::condition::{Args, HelperError, HelperFuture};
use crate::definitions::RuleTriggerEvent;
use crate::event::{HookDecision, HookEvent, HookEventType, SessionSource};
use crate::matching::selectors::Selection;
use crate::normalize::normalize_tool_fields;
use crate::seams::{
    CheckoutReads, LocalCheckout, NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest,
};
use crate::templates::Templates;

mod base_merge;
mod hub_store;
mod ownership;
mod project;
mod project_path;
mod release_bounds;
mod root_cache;
mod stop;

pub use hub_store::{HubDriverStore, OwnedHubDriverStore};

/// The event metadata key rule conditions read the session id from.
const PLATFORM_SESSION_ID: &str = "_platform_session_id";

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

    /// Apply verified clean-ledger releases for this delivery.
    fn release_clean_ledger<'a>(
        &'a mut self,
        _releases: &'a [CleanLedgerRelease],
    ) -> BoxFut<'a, Result<(), ReleaseError>> {
        Box::pin(async { Ok(()) })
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
}

/// The claim inputs of one merge (hooks.py:849-851): the task id a claim observer saw, and
/// whether the event reconciles claims through the projection (state_manager.py:562-567).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimMerge {
    pub reconcile: bool,
    pub observed_claim_task_id: Option<String>,
}

/// One persisted rule block. The telemetry record carries only the verdict metadata.
pub struct BlockAuditRow<'a> {
    pub rule_name: &'a str,
    pub condition: Option<&'a Value>,
    pub reason: &'a str,
}

/// Session variables and audit rows for the driver.
pub trait DriverStore: Send + Sync {
    /// Supply the integration and landing branches only for a capable session and a
    /// registered task checkout in its admitted project.
    fn base_merge_branches<'a>(
        &'a self,
        _session_id: Uuid,
        _project_id: Uuid,
        _checkout_root: &'a Path,
    ) -> BoxFut<'a, Option<BaseMergeBranches>> {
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
}

/// Opens a separate mutable definition reader for each pass.
pub type DefinitionReads = Arc<dyn Fn() -> Box<dyn AgentDefinitions + Send> + Send + Sync>;

/// The branches a trusted authority permits this session to merge into its task checkout.
pub struct BaseMergeBranches {
    pub integration: String,
    pub landing: String,
}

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

pub struct NativeRuleDriver<S, T> {
    pass: PassDriver,
    source: S,
    store: T,
    definitions: DefinitionReads,
    lifecycle: Arc<dyn DriverLifecycle>,
    open_node_checkout: Option<OpenNodeCheckout>,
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
            pass: PassDriver::new(CompiledRules::new(
                Arc::new(rule_functions),
                Arc::new(Templates::new()),
            )),
            source,
            store,
            definitions,
            lifecycle,
            open_node_checkout: None,
            rule_config: Box::new(RuleConfig::default),
            roots: Mutex::default(),
            sessions: Mutex::default(),
            counts: Mutex::default(),
        }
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
    ) -> Result<DriverOutcome, DriverError> {
        let DriverInput {
            event,
            supports_model_context,
            session_id,
            project,
            checkout_origin,
            tool_classes,
            deadline,
            admission,
            ownership,
            session_queries,
        } = input;
        // Dropped with this future: on completion, error, the caller's deadline or cancel.
        let _release = Release(admission);
        let event: &HookEvent = event;
        let started = Instant::now();
        // Same-session FIFO: tokio's mutex queues waiters in order; the guard drops on cancel.
        let slot = session_id.map(|id| self.slot(id));
        let _held = match &slot {
            Some(slot) => Some(slot.lock().await),
            None => None,
        };
        // hooks.py:385-412: a timeout re-raises on every event; otherwise stop refuses, and any
        // other event continues on empty variables with no merge (:838).
        let (snapshot, loaded) = match session_id {
            Some(id) => match self.store.load(id).await {
                Ok(variables) => (variables, true),
                Err(DriverError::DeadlineExceeded) => return Err(DriverError::DeadlineExceeded),
                Err(_) if matches!(event.event_type, HookEventType::Stop) => {
                    return Err(DriverError::StopLoadFailure);
                }
                Err(_) => (Map::new(), false),
            },
            None => (Map::new(), true),
        };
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
        let resolved_path =
            project_path::resolve(&self.store, &mut checkout, checkout_origin, project, root)
                .await?;
        let prepared = prepare_event(
            &mut checkout,
            event,
            session_id,
            can_rewrite_input,
            resolved_path,
        )?;
        let ownership = ownership.map(|given| ownership::LentOwnership::new(given, &prepared));
        let (mut base_merge_write, mut base_merge_git_step) = (false, false);
        if let (Some(session_id), PassProject::Project(project_id)) = (session_id, project)
            && loaded
        {
            base_merge_write = base_merge::conflicted_write(
                &self.store,
                &mut checkout,
                &prepared,
                session_id,
                project_id,
                deadline,
            )
            .await
            .is_some();
            base_merge_git_step = base_merge::git_step(
                &self.store,
                &mut checkout,
                &prepared,
                &event.data,
                session_id,
                project_id,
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
            metadata: &prepared.metadata,
            classes: tool_classes,
            project,
            checkout,
            deadline,
            is_spawned_agent,
            can_rewrite_input,
            aggregate_blocks: config.aggregate_blocks,
            allow_evaluations: Vec::new(),
            gates: Vec::new(),
            blocked_tool: String::new(),
            audit_step: None,
            refused_rule: None,
            step_notice: None,
            ownership,
            stop_analysis,
            session_queries: session_queries
                .map(|queries| queries as &mut (dyn HelperQueries + Send)),
            release_bounds: config.release_bounds,
        };
        let mut outcome = self.lifecycle.run(context, &mut runner).await?;
        let wire = event.event_type.as_str();
        let audit_session = session_id.map(|id| id.to_string()).unwrap_or_default();
        outcome
            .audit_records
            .extend(
                runner
                    .allow_evaluations
                    .drain(..)
                    .map(|evaluation| RuleAuditRecord {
                        rule_name: evaluation.rule_name,
                        result: RuleResult::Allow,
                        event: wire.to_owned(),
                        session_id: audit_session.clone(),
                        latency_ms: evaluation.latency_ms,
                    }),
            );
        let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        outcome
            .audit_records
            .extend(runner.gates.iter().map(|gate| RuleAuditRecord {
                rule_name: gate.rule_name.clone(),
                result: RuleResult::Block,
                event: wire.to_owned(),
                session_id: audit_session.clone(),
                latency_ms,
            }));
        if let Some(id) = session_id
            && outcome.response.decision == HookDecision::Block
            && (!runner.gates.is_empty() || runner.refused_rule.is_some())
        {
            let step = outcome
                .eager_changes
                .get("current_step")
                .or(runner.audit_step.as_ref())
                .or_else(|| snapshot.get("current_step"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|step| !step.is_empty())
                .unwrap_or("-");
            let tool_name = if runner.blocked_tool.is_empty() {
                "-"
            } else {
                runner.blocked_tool.as_str()
            };
            let reason = outcome.response.reason.as_deref();
            let rows = match runner.refused_rule {
                // A refusal's text can name another rule, so the row takes the check's own name.
                Some(rule_name) => vec![BlockAuditRow {
                    rule_name,
                    condition: None,
                    reason: reason.unwrap_or_default(),
                }],
                None => block_audit_rows(&runner.gates, reason),
            };
            self.store.audit(id, step, tool_name, &rows).await;
        }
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
            };
            self.store
                .merge(id, &outcome.eager_changes, &claims)
                .await?;
        }
        if let Some((pending, immediate)) = runner.step_notice {
            let pending = if loaded { pending.await? } else { Vec::new() };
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
        self.evaluate_with_optional_stop_analysis(input, None)
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        lock(&self.counts).clone()
    }
}

struct Runner<'d, S, T> {
    driver: &'d NativeRuleDriver<S, T>,
    /// The hook's own event type, which every rule of the pass reads (evaluation.py:580).
    hook_type: &'static str,
    metadata: &'d Map<String, Value>,
    classes: &'d ToolClassPolicy,
    project: PassProject,
    checkout: CheckoutReads<'d, DeliveryNode>,
    deadline: Instant,
    is_spawned_agent: bool,
    can_rewrite_input: bool,
    aggregate_blocks: bool,
    allow_evaluations: Vec<AllowEvaluation>,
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
    /// The delivery's session reads, when its caller supplied them.
    session_queries: Option<&'d mut (dyn HelperQueries + Send)>,
    /// The configured release bounds, cut to the deadline before each owner's release.
    release_bounds: ReleaseBounds,
}

impl<S: CompiledRuleSource, T: DriverStore> PassRunner for Runner<'_, S, T> {
    fn stop_analysis_host(&self) -> Option<StopAnalysisHost<'_>> {
        self.stop_analysis
    }

    fn fact_reads(&self) -> Option<(&dyn FactReads, Option<&str>)> {
        self.ownership.as_ref().map(ownership::LentOwnership::reads)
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
        Box::pin(async move {
            // The lifecycle allows an empty list before any pass (core.py:305).
            if triggers.is_empty() {
                return Err(DriverError::InputUnavailable);
            }
            let project_id = match self.project {
                PassProject::GlobalOnly => None,
                PassProject::Project(id) => Some(id),
            };
            // Keep the lifecycle's projected step for audit, including after replay.
            if mode == PassMode::Full {
                self.audit_step = variables.get("current_step").cloned();
            }
            // Resolve selection only when the lifecycle requests a pass, after its observers.
            let driver = self.driver;
            let definition = match variables.get("_agent_type").and_then(Value::as_str) {
                Some(name) if !name.is_empty() => {
                    let mut reader = (driver.definitions)();
                    let definition_project = project_id.map(|id| id.to_string());
                    match reader
                        .named_definition(name, definition_project.as_deref())
                        .await
                    {
                        Ok(Some(Ok(record))) if record.enabled => Some(record.rule_selection),
                        Ok(Some(Err(_))) => return Err(DriverError::DefinitionsUnavailable),
                        Ok(_) => None,
                        Err(HelperError::Deadline | HelperError::Cancelled) => {
                            return Err(DriverError::DeadlineExceeded);
                        }
                        Err(_) => return Err(DriverError::SeamUnavailable),
                    }
                }
                _ => None,
            };
            let agent = definition.as_ref().map(|selection| Selection {
                name: &selection.name,
                explicit: selection.rules.iter().map(String::as_str).collect(),
                include: selection.include.iter().map(String::as_str).collect(),
                exclude: selection.exclude.iter().map(String::as_str).collect(),
            });
            let mut data = data.clone();
            normalize_tool_fields(&mut self.checkout, &mut data, self.can_rewrite_input)
                .map_err(|_| DriverError::InputUnavailable)?;
            let input = PassInput {
                triggers,
                event_type: self.hook_type,
                project_id,
                project_path: None,
                data: &data,
                metadata: self.metadata,
                variables,
                is_spawned_agent: self.is_spawned_agent,
                agent: agent.as_ref(),
                tool_classes: self.classes,
                host: &RuleHelpers,
                path_host: None,
                can_rewrite_input: self.can_rewrite_input,
            };
            let outcome = driver
                .pass
                .evaluate_normalized(
                    &driver.source,
                    &input,
                    facts,
                    &mut self.checkout,
                    LoopScope {
                        mode,
                        aggregate_blocks: self.aggregate_blocks,
                        session_queries: self
                            .session_queries
                            .as_deref_mut()
                            .map(|queries| queries as &mut (dyn HelperQueries + Send)),
                        task_queries: None,
                    },
                    Some(&mut self.allow_evaluations),
                )
                .await
                .map_err(pass_error)?;
            if !outcome.gates.is_empty() {
                self.blocked_tool = tool_identity(&data);
                self.gates.extend(outcome.gates.iter().cloned());
            }
            Ok(outcome)
        })
    }
}

/// The copy of the event that observers, enforcement and the pass read (workflows/hooks.py:316-325,
/// core.py:259-278). The verified session id replaces any id that came with the event, and a
/// resolved project path replaces the metadata's (hook_project_path.py:62-63).
fn prepare_event(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    event: &HookEvent,
    session_id: Option<Uuid>,
    can_rewrite_input: bool,
    project_path: Option<String>,
) -> Result<HookEvent, DriverError> {
    let mut prepared = event.clone();
    if let Some(path) = project_path {
        prepared
            .metadata
            .insert("project_path".into(), Value::String(path));
    }
    prepared
        .data
        .entry("cwd")
        .or_insert_with(|| event.cwd.clone().map_or(Value::Null, Value::String));
    if let Some(Value::String(path)) = prepared.metadata.get("project_path")
        && !path.is_empty()
    {
        prepared
            .data
            .entry("project_path")
            .or_insert_with(|| Value::String(path.clone()));
    }
    normalize_tool_fields(checkout, &mut prepared.data, can_rewrite_input)
        .map_err(|_| DriverError::InputUnavailable)?;
    match session_id {
        Some(id) => prepared
            .metadata
            .insert(PLATFORM_SESSION_ID.into(), Value::String(id.to_string())),
        None => prepared.metadata.remove(PLATFORM_SESSION_ID),
    };
    Ok(prepared)
}

fn checkout_revision(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    cwd: &Path,
    revision: &str,
    deadline: Instant,
) -> Option<String> {
    let output = checkout_git(
        checkout,
        cwd,
        ["rev-parse", "--verify", "-q", revision],
        deadline,
    )?;
    let oid = std::str::from_utf8(&output).ok()?.trim();
    (matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| oid.to_owned())
}

fn checkout_git<const N: usize>(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    cwd: &Path,
    args: [&str; N],
    deadline: Instant,
) -> Option<Vec<u8>> {
    let timeout = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_secs(5));
    if timeout.as_millis() == 0 {
        return None;
    }
    let output = checkout
        .run_git(cwd, &args.map(OsString::from), None, timeout)
        .ok()?
        .ok()?;
    (output.status == GitExit::Code(0)).then_some(output.stdout)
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
    if let Some(reason) = reason
        && let Some((name, _)) = reason
            .strip_prefix(GATE_HEADER)
            .and_then(|text| text.strip_prefix('['))
            .and_then(|text| text.split_once(']'))
        && !name.is_empty()
        && !gates.iter().any(|gate| gate.rule_name == name)
    {
        rows.push(BlockAuditRow {
            rule_name: name,
            condition: None,
            reason,
        });
    }
    rows
}

/// An unconfigured remote reader refuses a checkout read without a local fallback.
struct DeliveryNode(Option<Box<dyn NodeCheckoutBackend + Send>>);

impl NodeCheckoutBackend for DeliveryNode {
    fn read(&mut self, machine_id: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        self.0
            .as_mut()
            .ok_or(NodeReadError::TransportClosed)?
            .read(machine_id, request)
    }
}

/// The production helper host for the rule pass and the step check: it admits the shared
/// argument-only helpers, so a handler's `when` sees the rule pass's helper set
/// (templating.py:292-301). An unbound name fails with `HelperError`.
#[derive(Debug, Default)]
pub struct RuleHelpers;

impl RuleHelpers {
    pub fn new() -> Self {
        Self
    }
}

impl HelperHost for RuleHelpers {
    fn task_id<'a>(
        &'a self,
        _reference: &'a str,
    ) -> crate::condition::rule_queries::QueryFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    /// `datetime.now(UTC)`, read on each call (`time_windows.py:95`).
    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        Ok(chrono::Utc::now())
    }

    fn has_function(&self, name: &str) -> bool {
        has_argument_helper(name)
    }

    fn call<'a>(
        &'a self,
        _context: HelperContext<'a>,
        name: &'a str,
        args: Args,
    ) -> HelperFuture<'a> {
        Box::pin(
            async move { call_argument_helper(name, &args).unwrap_or(Err(HelperError::Exception)) },
        )
    }
}

fn pass_error(error: PassError) -> DriverError {
    match error {
        PassError::DefinitionsUnavailable => DriverError::DefinitionsUnavailable,
        PassError::DeadlineExceeded => DriverError::DeadlineExceeded,
        PassError::InputUnavailable => DriverError::InputUnavailable,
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
