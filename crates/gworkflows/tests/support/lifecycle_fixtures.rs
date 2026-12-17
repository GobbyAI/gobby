//! The native lifecycle binding and scripted, passive observer and pass inputs.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::route_family::BoxFut;
use gobby_workflows::definitions::{Delivery, RuleTriggerEvent};
use gobby_workflows::engine::driver::{DriverError, DriverOutcome, PassProject};
use gobby_workflows::engine::pass::{BlockGate, Outcome, PassOutcome};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::driver_cases::{DriverLifecycle, LifecycleContext, PassMode, PassRunner, event};

pub use gobby_workflows::engine::observers::{ObservationKind, ObserverResult, Observers};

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
    ) -> BoxFut<'a, Result<PassOutcome, DriverError>> {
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
            Ok(PassOutcome {
                response,
                outcome,
                eager_changes: Map::new(),
                receipt_variables: Map::new(),
                audit_order: matched.clone(),
                matched,
                proxy_hooks: Vec::new(),
                tool_scope: None,
                gates: self
                    .gates
                    .iter()
                    .map(|gate| BlockGate {
                        rule_name: gate.name.clone(),
                        reason: gate.reason.clone(),
                        condition: None,
                        acknowledge_variable: None,
                        delivery: Delivery::Eager,
                        recovery_when: None,
                        retry_limit: false,
                    })
                    .collect(),
            })
        })
    }
}

/// The native lifecycle with the given observers and the default fixture seams.
pub fn subject(observers: Arc<dyn Observers>) -> impl DriverLifecycle {
    crate::lifecycle_rewrite::subject(crate::lifecycle_rewrite::Seams {
        observers,
        ..Default::default()
    })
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
                tool_classes: &ToolClassPolicy::default(),
                variables,
                can_rewrite_input: false,
                supports_model_context: false,
                is_spawned_agent: false,
                deadline: Instant::now() + Duration::from_secs(5),
                base_merge_write: false,
                base_merge_git_step: false,
                config: Default::default(),
            },
            pass,
        )
        .await
}
