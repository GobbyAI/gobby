//! The native rule driver: one pass per hook event, serialized per session, bounded by the
//! caller's deadline, with session variables loaded and merged through a store.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gobby_core::git_child::GitExit;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::json::{CANONICAL, Json, dumps};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation, mutate_in};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::PassError;
use super::compiled::{CompiledRuleSource, CompiledRules, rule_functions};
use super::driver::{
    AdmissionRelease, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, PassProject,
    RuleAuditRecord, RuleDriver, RuleResult,
};
use super::eval_context::{ProjectRecord, RuleConfig};
use super::lifecycle::tool_identity;
pub use super::pass::PassMode;
use super::pass::{
    AllowEvaluation, BlockGate, CheckoutHelpers, GATE_HEADER, HelperContext, HelperHost, LoopScope,
    Outcome, PassDriver, PassInput, PassOutcome,
};
use super::tool_class::ToolClassPolicy;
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
mod project;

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
    pub is_spawned_agent: bool,
    pub deadline: Instant,
    /// Driver-set from the original input; the post-rewrite recheck never carries it.
    pub base_merge_write: bool,
    /// Driver-set from the original input; the post-rewrite replay keeps it only when the
    /// rewrite put the command launcher before that command and changed nothing else.
    pub base_merge_git_step: bool,
    pub config: RuleConfig,
}

/// One rule pass for exactly one trigger.
pub trait PassRunner: Send {
    /// Read a merge HEAD from the admitted checkout for passive commit observation.
    fn authored_merge_head(&mut self, _cwd: &Path) -> Option<String> {
        None
    }

    /// Lend the delivery's checkout helpers to the step check.
    fn checkout(&mut self) -> Option<&mut dyn CheckoutHelpers> {
        None
    }

    /// Read the admitted project.
    fn project(&mut self) -> BoxFut<'_, Result<Option<ProjectRecord>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    fn task_commits(&mut self, _task: Uuid) -> BoxFut<'_, Result<Option<bool>, DriverError>> {
        Box::pin(async { Ok(None) })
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
        event: &HookEvent,
        session_id: Option<Uuid>,
        project: PassProject,
        checkout_origin: EpochScope,
        tool_classes: &ToolClassPolicy,
        deadline: Instant,
    ) -> Result<DriverOutcome, DriverError> {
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
        // before running a tool. Until it is wired, refuse before reading the definition.
        if event.event_type == HookEventType::BeforeTool
            && snapshot
                .get("_agent_type")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty())
        {
            return Err(DriverError::SeamUnavailable);
        }
        let can_rewrite_input = event.source == SessionSource::Claude;
        let is_spawned_agent = python_truthy(snapshot.get("is_spawned_agent"));
        let local_checkout = LocalCheckout::default();
        let mut node_checkout = DeliveryNode(match checkout_origin {
            EpochScope::Local => None,
            EpochScope::Remote(_) => self.open_node_checkout.as_ref().map(|open| open()),
        });
        let mut checkout = CheckoutReads::new(
            checkout_origin,
            event.cwd.as_deref().unwrap_or_default(),
            &local_checkout,
            &mut node_checkout,
        );
        let prepared = prepare_event(&mut checkout, event, session_id, can_rewrite_input)?;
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
        let config = (self.rule_config)();
        let context = LifecycleContext {
            event: &prepared,
            session_id,
            project,
            tool_classes,
            variables: &snapshot,
            can_rewrite_input,
            is_spawned_agent,
            deadline,
            base_merge_write,
            base_merge_git_step,
            config,
        };
        let mut runner = Runner {
            driver: self,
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
            full_pass_step: None,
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
            && !runner.gates.is_empty()
        {
            let step = outcome
                .eager_changes
                .get("current_step")
                .or(runner.full_pass_step.as_ref())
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
            let rows = block_audit_rows(&runner.gates, outcome.response.reason.as_deref());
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
        Box::pin(async move {
            let DriverInput {
                event,
                session_id,
                project,
                checkout_origin,
                tool_classes,
                deadline,
                admission,
            } = input;
            let _release = Release(admission);
            let event: &HookEvent = event;
            let bounded = self.admitted(
                event,
                session_id,
                project,
                checkout_origin,
                tool_classes,
                deadline,
            );
            tokio::time::timeout_at(deadline.into(), bounded)
                .await
                .unwrap_or(Err(DriverError::DeadlineExceeded))
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        lock(&self.counts).clone()
    }
}

struct Runner<'d, S, T> {
    driver: &'d NativeRuleDriver<S, T>,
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
    full_pass_step: Option<Value>,
}

impl<S: CompiledRuleSource, T: DriverStore> PassRunner for Runner<'_, S, T> {
    fn authored_merge_head(&mut self, cwd: &Path) -> Option<String> {
        let head = checkout_revision(&mut self.checkout, cwd, "HEAD^{commit}", self.deadline)?;
        // Prove the second parent of the commit actually read, even if HEAD moves.
        checkout_revision(&mut self.checkout, cwd, &format!("{head}^2"), self.deadline)?;
        Some(head)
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

    fn evaluate<'a>(
        &'a mut self,
        triggers: &'a [RuleTriggerEvent],
        data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
        facts: &'a Map<String, Value>,
        mode: PassMode,
    ) -> BoxFut<'a, Result<PassOutcome, DriverError>> {
        Box::pin(async move {
            let [trigger] = triggers else {
                return Err(DriverError::InputUnavailable);
            };
            let project_id = match self.project {
                PassProject::GlobalOnly => None,
                PassProject::Project(id) => Some(id),
            };
            // Keep the lifecycle's projected step for audit, including after replay.
            if mode == PassMode::Full {
                self.full_pass_step = variables.get("current_step").cloned();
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
                event: *trigger,
                project_id,
                project_path: None,
                data: &data,
                metadata: self.metadata,
                variables,
                is_spawned_agent: self.is_spawned_agent,
                agent: agent.as_ref(),
                tool_classes: self.classes,
                host: &ArgumentHelpers,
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
/// core.py:259-278). The verified session id replaces any id that came with the event.
fn prepare_event(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    event: &HookEvent,
    session_id: Option<Uuid>,
    can_rewrite_input: bool,
) -> Result<HookEvent, DriverError> {
    let mut prepared = event.clone();
    prepared
        .data
        .entry("cwd")
        .or_insert_with(|| event.cwd.clone().map_or(Value::Null, Value::String));
    if let Some(Value::String(path)) = event.metadata.get("project_path")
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

/// Admits the shared argument-only helpers to native condition evaluation.
struct ArgumentHelpers;

impl HelperHost for ArgumentHelpers {
    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        Err(HelperError::UnavailableReader)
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

/// The hub store: `session_variables` and block rows in `workflow_audit_log`.
pub struct HubDriverStore<'p> {
    pool: &'p Pool,
    machine_id: Option<Uuid>,
}

impl<'p> HubDriverStore<'p> {
    pub fn new(pool: &'p Pool) -> Self {
        Self {
            pool,
            machine_id: None,
        }
    }

    /// Name the machine whose checkout roots the project read returns. Without one, no project
    /// is read.
    pub fn with_machine_id(mut self, machine_id: Uuid) -> Self {
        self.machine_id = Some(machine_id);
        self
    }

    /// task_claim_projection.py:29-113: rewrite the claim keys from the task rows the session
    /// owns. The rows are locked before `mutate_in` takes the variable lock and never while it
    /// is held, so a claim stored in between ends the transaction and retries with its row.
    async fn merge_claims(
        &self,
        session_id: Uuid,
        changes: &Map<String, Value>,
        claims: &ClaimMerge,
    ) -> Result<(), DriverError> {
        let mut keys: Vec<&str> = changes.keys().map(String::as_str).collect();
        keys.extend(["claimed_tasks", "task_claimed", "task_has_commits"]);
        let mut task_ids = claim_ids(changes);
        task_ids.extend(claim_ids(&self.load(session_id).await?));
        task_ids.extend(claims.observed_claim_task_id.clone());
        loop {
            let locked: Vec<&String> = task_ids.iter().collect();
            let uncovered = self
                .pool
                .transaction(None, async |txn| -> Result<_, SessionVariableError> {
                    let rows = txn
                        .query(LOCK_CLAIMS, &[&locked, &session_id.to_string()])
                        .await?;
                    let mut covered = task_ids.clone();
                    let mut owned = Map::new();
                    for row in rows {
                        let id: String = row.get(0);
                        covered.insert(id.clone());
                        if row.get(2) {
                            // :60: Python reads a zero seq_num as absent.
                            let label = match row.get::<_, Option<i32>>(1) {
                                Some(seq) if seq != 0 => format!("#{seq}"),
                                _ => id[..8].to_owned(),
                            };
                            owned.insert(id, Value::String(label));
                        }
                    }
                    mutate_in(txn, session_id, &keys, false, |variables| {
                        let current = claim_ids(variables);
                        if !current.is_subset(&covered) {
                            return (Some(current), false);
                        }
                        // :89-93: the stored selection survives the changes while it is still
                        // owned; with no claim state, a sole claim is the active one.
                        let mut active = variables
                            .get("active_task_id")
                            .and_then(Value::as_str)
                            .filter(|id| owned.contains_key(*id))
                            .map(str::to_owned);
                        if active.is_none() && owned.len() == 1 && current.is_empty() {
                            active = owned.keys().next().cloned();
                        }
                        variables.extend(changes.iter().map(|(k, v)| (k.clone(), v.clone())));
                        variables.insert("active_task_id".to_owned(), active.into());
                        variables.insert("task_claimed".to_owned(), (!owned.is_empty()).into());
                        if owned.is_empty() {
                            variables.insert("task_has_commits".to_owned(), false.into());
                        }
                        variables.insert("claimed_tasks".to_owned(), Value::Object(owned));
                        (None, true)
                    })
                    .await
                })
                .await
                .map_err(merge_error)?;
            match uncovered {
                Some(current) => task_ids.extend(current),
                None => return Ok(()),
            }
        }
    }
}

/// task_claim_projection.py:16-26 `_claim_ids`: a malformed id is not a claim.
fn claim_ids(variables: &Map<String, Value>) -> BTreeSet<String> {
    variables
        .get("claimed_tasks")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::keys)
        .filter_map(|id| Uuid::parse_str(id).ok())
        .map(|id| id.to_string())
        .collect()
}

/// hooks.py:62, :385-386, :864-865: a canceled statement (SQLSTATE 57014, psycopg
/// `QueryCanceled`) is a database timeout, which re-raises.
fn statement_error(sqlstate: Option<&str>) -> DriverError {
    match sqlstate {
        Some("57014") => DriverError::DeadlineExceeded,
        _ => DriverError::SeamUnavailable,
    }
}

fn merge_error(error: SessionVariableError) -> DriverError {
    match error {
        SessionVariableError::Transaction(TransactionError::Server(error)) => {
            statement_error(error.code().map(|code| code.code()))
        }
        _ => DriverError::SeamUnavailable,
    }
}

const LOAD_VARIABLES: &str =
    "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid";
/// task_claim_projection.py:53-55. `tasks.id` sorts by uuid; a bare `id` would name the text
/// output column.
const LOCK_CLAIMS: &str = "SELECT id::text, seq_num, \
     claimed_by_session_id IS NOT DISTINCT FROM $2::text::uuid AND closed_at IS NULL \
     FROM tasks WHERE id = ANY($1::text[]::uuid[]) OR claimed_by_session_id = $2::text::uuid \
     ORDER BY tasks.id FOR UPDATE";
const INSERT_BLOCK: &str = "INSERT INTO workflow_audit_log (session_id, step, event_type, rule_id, \
     result, tool_name, condition, reason) \
     VALUES ($1::text::uuid, $2, 'rule_eval', $3, 'block', $4, $5, $6)";

impl DriverStore for HubDriverStore<'_> {
    fn project(&self, project_id: Uuid) -> BoxFut<'_, Result<Option<ProjectRecord>, DriverError>> {
        Box::pin(project::read(self.pool, self.machine_id, project_id))
    }

    fn load(&self, session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        Box::pin(async move {
            let client = self
                .pool
                .get()
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            let row = client
                .query_opt(LOAD_VARIABLES, &[&session_id.to_string()])
                .await
                .map_err(|error| statement_error(error.code().map(|code| code.code())))?;
            let Some(row) = row else {
                return Ok(Map::new());
            };
            match serde_json::from_str(&row.get::<_, String>(0)) {
                Ok(Value::Object(variables)) => Ok(variables),
                Ok(_) => Ok(Map::new()),
                Err(_) => Err(DriverError::SeamUnavailable),
            }
        })
    }

    /// state_manager.py:563-574 `merge_variables`: a merge that reconciles or carries an observed
    /// claim projects the owned claims; any other is the scoped update under the session's lock.
    fn merge<'a>(
        &'a self,
        session_id: Uuid,
        changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if claims.reconcile || claims.observed_claim_task_id.is_some() {
                return self.merge_claims(session_id, changes, claims).await;
            }
            let keys: Vec<&str> = changes.keys().map(String::as_str).collect();
            let lock = SessionVariableMutation { session_id };
            self.pool
                .transaction(Some(&lock), async |txn| {
                    mutate_in(txn, session_id, &keys, false, |variables| {
                        variables.extend(changes.iter().map(|(k, v)| (k.clone(), v.clone())));
                        ((), true)
                    })
                    .await
                })
                .await
                .map_err(merge_error)
        })
    }

    fn audit<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let id = session_id.to_string();
            for row in rows {
                let condition = match row.condition {
                    None => "-".to_owned(),
                    Some(value) => match dumps(&Json::from(value), CANONICAL) {
                        Ok(encoded) => encoded,
                        Err(error) => {
                            tracing::warn!("Workflow audit condition encoding failed: {error:?}");
                            continue;
                        }
                    },
                };
                let written = match self.pool.get().await {
                    Ok(client) => client
                        .execute(
                            INSERT_BLOCK,
                            &[
                                &id,
                                &step,
                                &row.rule_name,
                                &tool_name,
                                &condition,
                                &row.reason,
                            ],
                        )
                        .await
                        .map(drop)
                        .map_err(|error| error.to_string()),
                    Err(error) => Err(error.to_string()),
                };
                if let Err(error) = written {
                    // block_audit.py:62-63.
                    tracing::warn!("Workflow block audit failed: {error}");
                }
            }
        })
    }
}
