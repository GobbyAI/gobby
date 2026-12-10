//! Test-owned driver contract. The red subject evaluates the available pure pass directly.

use std::future::{Future, pending, ready};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::definitions::{
    DefinitionsUnavailable, Delivery, RuleEffect, RuleTriggerEvent, StoredRule,
};
use gobby_workflows::engine::PassError;
use gobby_workflows::engine::compiled::{
    CompiledRuleSource, CompiledRules, RevisionVector, rule_functions,
};
use gobby_workflows::engine::driver::{
    AdmissionRelease, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, PassProject,
    RuleDriver,
};
use gobby_workflows::engine::pass::{HelperHost, PassDriver, PassInput, PassOutcome};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// Red-only mirror of the approved production lifecycle seam (6c4a88b5).
pub struct LifecycleContext<'a> {
    pub event: &'a HookEvent,
    pub session_id: Option<Uuid>,
    pub project: PassProject,
    pub variables: &'a Map<String, Value>,
    pub can_rewrite_input: bool,
    pub is_spawned_agent: bool,
    pub deadline: Instant,
    /// Driver-set from the original input; the post-rewrite recheck never carries it.
    pub base_merge_write: bool,
}

/// Which effects one rule loop runs; the post-rewrite replay runs block effects only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassMode {
    Full,
    BlockEffectsOnly,
}

/// A proxy hook the pass deferred until every original-input denial passed
/// (evaluation.py:79,734).
#[derive(Debug, Clone, PartialEq)]
pub struct DeferredProxyHook {
    pub rule_id: Uuid,
    pub rule_name: String,
    pub effect: RuleEffect,
}

/// One rendered denial with its delivery metadata (evaluation.py:95-105).
#[derive(Debug, Clone, PartialEq)]
pub struct BlockGate {
    pub rule_name: String,
    pub reason: String,
    pub acknowledge_variable: Option<String>,
    pub delivery: Delivery,
    pub recovery_when: Option<String>,
}

/// Red-only pass-result carrier (ruling 0bc74acb). The lifecycle assembles the final
/// response from the first pass plus the block-only replay's gates (core.py:784-805).
#[derive(Debug, Clone, PartialEq)]
pub struct PassResult {
    pub pass: PassOutcome,
    pub proxy_hooks: Vec<DeferredProxyHook>,
    pub gates: Vec<BlockGate>,
}

impl From<PassOutcome> for PassResult {
    fn from(pass: PassOutcome) -> Self {
        Self {
            pass,
            proxy_hooks: Vec::new(),
            gates: Vec::new(),
        }
    }
}

pub trait PassRunner: Send {
    fn evaluate<'a>(
        &'a mut self,
        triggers: &'a [RuleTriggerEvent],
        data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
        facts: &'a Map<String, Value>,
        mode: PassMode,
    ) -> BoxFut<'a, Result<PassResult, DriverError>>;
}

pub trait DriverLifecycle: Send + Sync {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub session_id: Option<Uuid>,
    pub project: PassProject,
    pub can_rewrite_input: bool,
    pub is_spawned_agent: bool,
    pub variables: Map<String, Value>,
    pub budget_was_present: bool,
}

#[derive(Default)]
pub struct Probe {
    pub seen: Mutex<Vec<Seen>>,
    pub loads: AtomicUsize,
    // Green binds subject() to a single in-memory implementation of the native
    // session-variable and audit store seam, reading and writing this map.
    pub persisted: Mutex<Map<String, Value>>,
    pub unavailable: AtomicBool,
}

impl Probe {
    pub fn trace(&self) -> Vec<Seen> {
        self.seen.lock().expect("fixture trace").clone()
    }
    pub fn variables(&self) -> Map<String, Value> {
        self.persisted.lock().expect("fixture variables").clone()
    }
}

/// Scripted benign observation; never launches an external effect or reads a reference.
pub struct ObserveNote {
    pub probe: Arc<Probe>,
    pub triggers: Vec<RuleTriggerEvent>,
    pub facts: Map<String, Value>,
}

impl ObserveNote {
    pub fn standard(probe: Arc<Probe>) -> Self {
        Self {
            probe,
            triggers: vec![RuleTriggerEvent::TurnEnd],
            facts: Map::new(),
        }
    }
}

impl DriverLifecycle for ObserveNote {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            self.probe.seen.lock().expect("fixture trace").push(Seen {
                session_id: context.session_id,
                project: context.project,
                can_rewrite_input: context.can_rewrite_input,
                is_spawned_agent: context.is_spawned_agent,
                variables: context.variables.clone(),
                budget_was_present: context.deadline > Instant::now(),
            });
            // A hanging synthetic observer, bounded by the driver under test.
            if context.event.data.get("fixture_pause") == Some(&json!(true)) {
                pending::<()>().await;
            }
            let result = pass
                .evaluate(
                    &self.triggers,
                    &context.event.data,
                    context.variables,
                    &self.facts,
                    PassMode::Full,
                )
                .await?
                .pass;
            Ok(DriverOutcome {
                response: result.response,
                eager_changes: result.eager_changes,
                staged_effects: Default::default(),
                outcome: result.outcome,
                audit_records: Vec::new(),
            })
        })
    }
}

#[derive(Default)]
pub struct Admission(pub usize);
impl AdmissionRelease for Admission {
    fn release(&mut self) {
        self.0 += 1;
    }
}

pub fn event(source: SessionSource) -> HookEvent {
    HookEvent {
        event_type: HookEventType::Stop,
        session_id: "fixture-provider-session".into(),
        source,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Map::new(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

pub fn input<'a>(
    event: &'a mut HookEvent,
    session_id: Option<Uuid>,
    classes: &'a ToolClassPolicy,
    admission: &'a mut Admission,
) -> DriverInput<'a> {
    DriverInput {
        event,
        session_id,
        project: PassProject::GlobalOnly,
        tool_classes: classes,
        deadline: Instant::now() + Duration::from_secs(5),
        admission,
    }
}

pub fn note_row() -> StoredRule {
    StoredRule {
        id: Uuid::from_u128(1),
        project_id: None,
        name: "fixture-note".into(),
        priority: 10,
        definition: Some(
            json!({"event": "turn_end", "mandatory": true, "effects": [{"type": "set_variable", "variable": "fixture_seen", "value": true}]}),
        ),
        tags: Vec::new(),
        source: "installed".into(),
    }
}

pub fn fact_row() -> StoredRule {
    StoredRule {
        definition: Some(
            json!({"event": "turn_end", "mandatory": true, "when": "fixture_label == 'sample'", "effects": [{"type": "set_variable", "variable": "fixture_fact_seen", "value": true}]}),
        ),
        ..note_row()
    }
}

struct Source {
    rows: Vec<StoredRule>,
    probe: Arc<Probe>,
}
impl CompiledRuleSource for Source {
    fn revisions(
        &self,
    ) -> impl Future<Output = Result<RevisionVector, DefinitionsUnavailable>> + Send {
        ready(if self.probe.unavailable.load(Ordering::SeqCst) {
            Err(DefinitionsUnavailable)
        } else {
            Ok(RevisionVector {
                rules: 1,
                agents: 1,
                step_workflows: 1,
            })
        })
    }
    fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        _project_id: Option<Uuid>,
    ) -> impl Future<Output = Result<Vec<StoredRule>, DefinitionsUnavailable>> + Send {
        self.probe.loads.fetch_add(1, Ordering::SeqCst);
        ready(Ok(self
            .rows
            .iter()
            .filter(|row| {
                row.definition
                    .as_ref()
                    .and_then(|body| body["event"].as_str())
                    .and_then(RuleTriggerEvent::from_wire)
                    .is_some_and(|trigger| triggers.contains(&trigger))
            })
            .cloned()
            .collect()))
    }
}

struct NoHelpers;
impl HelperHost for NoHelpers {
    fn has_function(&self, _name: &str) -> bool {
        false
    }
    fn call<'a>(&'a self, _name: &'a str, _args: Args) -> HelperFuture<'a> {
        Box::pin(async { Err(HelperError::Exception) })
    }
}

fn pass_error(error: PassError) -> DriverError {
    match error {
        PassError::DefinitionsUnavailable => DriverError::DefinitionsUnavailable,
        PassError::DeadlineExceeded => DriverError::DeadlineExceeded,
        PassError::InputUnavailable => DriverError::InputUnavailable,
    }
}

struct DirectPass<'a> {
    driver: &'a PassDriver,
    source: &'a Source,
    metadata: &'a Map<String, Value>,
    classes: &'a ToolClassPolicy,
    project: PassProject,
}

impl PassRunner for DirectPass<'_> {
    fn evaluate<'a>(
        &'a mut self,
        triggers: &'a [RuleTriggerEvent],
        data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
        _facts: &'a Map<String, Value>,
        _mode: PassMode,
    ) -> BoxFut<'a, Result<PassResult, DriverError>> {
        // Red deliberately ignores trigger cardinality and separate facts.
        Box::pin(async move {
            let local = LocalCheckout::default();
            let mut node = ScriptedCheckout::new(std::iter::empty());
            let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
            let pass = PassInput {
                event: triggers
                    .first()
                    .copied()
                    .unwrap_or(RuleTriggerEvent::TurnEnd),
                project_id: match self.project {
                    PassProject::GlobalOnly => None,
                    PassProject::Project(id) => Some(id),
                },
                data,
                metadata: self.metadata,
                variables,
                is_spawned_agent: false,
                agent: None,
                tool_classes: self.classes,
                host: &NoHelpers,
                can_rewrite_input: false,
            };
            self.driver
                .evaluate(self.source, &pass, &mut reads)
                .await
                .map(PassResult::from)
                .map_err(pass_error)
        })
    }
}

struct UnserializedDriver {
    pass: PassDriver,
    source: Source,
    lifecycle: Arc<dyn DriverLifecycle>,
}

impl RuleDriver for UnserializedDriver {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            // Red baseline: available pure pass, no FIFO, state or deadline.
            let variables = Map::new();
            let mut pass = DirectPass {
                driver: &self.pass,
                source: &self.source,
                metadata: &input.event.metadata,
                classes: input.tool_classes,
                project: input.project,
            };
            let context = LifecycleContext {
                event: input.event,
                session_id: input.session_id,
                project: input.project,
                variables: &variables,
                can_rewrite_input: false,
                is_spawned_agent: false,
                deadline: input.deadline,
                base_merge_write: false,
            };
            self.lifecycle.run(context, &mut pass).await
        })
    }
    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// Green changes this adapter to the native driver and implements the required seam there.
pub fn subject(
    rows: Vec<StoredRule>,
    probe: Arc<Probe>,
    lifecycle: Arc<dyn DriverLifecycle>,
) -> impl RuleDriver {
    UnserializedDriver {
        pass: PassDriver::new(CompiledRules::new(
            Arc::new(rule_functions),
            Arc::new(Templates::new()),
        )),
        source: Source { rows, probe },
        lifecycle,
    }
}
