//! Red-only lifecycle adapter and scripted, passive observer and pass inputs.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::route_family::BoxFut;
use gobby_workflows::definitions::{Delivery, RuleTriggerEvent};
use gobby_workflows::engine::driver::{DriverError, DriverOutcome, PassProject};
use gobby_workflows::engine::pass::{Outcome, PassOutcome};
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::driver_cases::{
    BlockGate, DriverLifecycle, LifecycleContext, PassMode, PassResult, PassRunner, event,
};

/// Test-owned mirror of the approved six ordinary observer dispatch kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ObservationKind {
    Interrupt,
    Terminal,
    Plan,
    Context,
    Commit,
    Mcp,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ObserverResult {
    Changed(Map<String, Value>),
    Unchanged,
    Failed,
    Deadline,
}

pub trait Observers: Send + Sync {
    fn observe<'a>(
        &'a self,
        kind: ObservationKind,
        event: &'a HookEvent,
        variables: &'a Map<String, Value>,
        session_id: Option<Uuid>,
    ) -> BoxFut<'a, ObserverResult>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct ObservationRead {
    pub kind: ObservationKind,
    pub event: HookEventType,
    pub variables: Map<String, Value>,
}

/// No I/O: a fixture response is either an inert note delta or a typed status.
#[derive(Default)]
pub struct ScriptedObservers {
    pub results: BTreeMap<ObservationKind, ObserverResult>,
    reads: Mutex<Vec<ObservationRead>>,
}

impl ScriptedObservers {
    pub fn new(results: impl IntoIterator<Item = (ObservationKind, ObserverResult)>) -> Self {
        Self {
            results: results.into_iter().collect(),
            reads: Mutex::new(Vec::new()),
        }
    }

    pub fn reads(&self) -> Vec<ObservationRead> {
        self.reads.lock().expect("fixture observer reads").clone()
    }
}

impl Observers for ScriptedObservers {
    fn observe<'a>(
        &'a self,
        kind: ObservationKind,
        event: &'a HookEvent,
        variables: &'a Map<String, Value>,
        _session_id: Option<Uuid>,
    ) -> BoxFut<'a, ObserverResult> {
        Box::pin(async move {
            self.reads
                .lock()
                .expect("fixture observer reads")
                .push(ObservationRead {
                    kind,
                    event: event.event_type,
                    variables: variables.clone(),
                });
            self.results
                .get(&kind)
                .cloned()
                .unwrap_or(ObserverResult::Unchanged)
        })
    }
}

pub fn note(key: &str, value: Value) -> ObserverResult {
    ObserverResult::Changed(Map::from_iter([(key.into(), value)]))
}

#[derive(Debug, Clone, PartialEq)]
pub struct PassRead {
    pub triggers: Vec<RuleTriggerEvent>,
    pub variables: Map<String, Value>,
}

/// Synthetic denial feedback only. No action, approval, or external operation.
#[derive(Debug, Clone, PartialEq)]
pub struct NoteGate {
    pub name: String,
    pub reason: String,
}

#[derive(Default)]
pub struct ScriptedPass {
    pub response: HookResponse,
    pub gates: Vec<NoteGate>,
    /// A harmless stand-in for a rule that reports a note read from its snapshot.
    pub feedback_key: Option<String>,
    pub reads: Vec<PassRead>,
}

impl PassRunner for ScriptedPass {
    fn evaluate<'a>(
        &'a mut self,
        triggers: &'a [RuleTriggerEvent],
        _data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
        _facts: &'a Map<String, Value>,
        _mode: PassMode,
    ) -> BoxFut<'a, Result<PassResult, DriverError>> {
        Box::pin(async move {
            self.reads.push(PassRead {
                triggers: triggers.to_vec(),
                variables: variables.clone(),
            });
            let mut response = self.response.clone();
            if let Some(text) = self
                .feedback_key
                .as_ref()
                .and_then(|key| variables.get(key))
                .and_then(Value::as_str)
            {
                response.add_context([("fixture-observation".into(), text.into())], false);
            }
            let outcome = if self.gates.is_empty() {
                Outcome::MatchedAllow
            } else {
                response.decision = HookDecision::Block;
                // Existing pure pass emits ordered, unaggregated gate texts.
                response.reason = Some(
                    self.gates
                        .iter()
                        .map(|gate| {
                            format!("Rule enforced by Gobby: [{}]\n{}", gate.name, gate.reason)
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n"),
                );
                Outcome::Block
            };
            let matched = (0..self.gates.len().max(1))
                .map(|index| Uuid::from_u128(index as u128 + 1))
                .collect::<Vec<_>>();
            Ok(PassResult {
                pass: PassOutcome {
                    response,
                    outcome,
                    eager_changes: Map::new(),
                    audit_order: matched.clone(),
                    matched,
                },
                proxy_hooks: Vec::new(),
                gates: self
                    .gates
                    .iter()
                    .map(|gate| BlockGate {
                        rule_name: gate.name.clone(),
                        reason: gate.reason.clone(),
                        acknowledge_variable: None,
                        delivery: Delivery::Eager,
                        recovery_when: None,
                    })
                    .collect(),
            })
        })
    }
}

/// Red baseline: invoke the available pass once, with its response unchanged.
/// It has neither lifecycle aggregation nor observer dispatch.
struct PassThroughLifecycle;

impl DriverLifecycle for PassThroughLifecycle {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let trigger = RuleTriggerEvent::from_wire(context.event.event_type.as_str())
                .ok_or(DriverError::InputUnavailable)?;
            let result = pass
                .evaluate(
                    &[trigger],
                    &context.event.data,
                    context.variables,
                    &Map::new(),
                    PassMode::Full,
                )
                .await?
                .pass;
            Ok(DriverOutcome {
                response: result.response,
                eager_changes: result.eager_changes,
                outcome: result.outcome,
                staged_effects: Default::default(),
                audit_records: Vec::new(),
            })
        })
    }
}

/// Green changes this binding to the native lifecycle with the given observers.
pub fn subject(_observers: Arc<dyn Observers>) -> impl DriverLifecycle {
    PassThroughLifecycle
}

pub fn hook(kind: HookEventType) -> HookEvent {
    HookEvent {
        event_type: kind,
        ..event(SessionSource::Codex)
    }
}

pub async fn run_case(
    lifecycle: &impl DriverLifecycle,
    hook: &HookEvent,
    variables: &Map<String, Value>,
    pass: &mut ScriptedPass,
) -> Result<DriverOutcome, DriverError> {
    lifecycle
        .run(
            LifecycleContext {
                event: hook,
                session_id: Some(Uuid::from_u128(501)),
                project: PassProject::GlobalOnly,
                variables,
                can_rewrite_input: false,
                is_spawned_agent: false,
                deadline: Instant::now() + Duration::from_secs(5),
                base_merge_write: false,
            },
            pass,
        )
        .await
}
