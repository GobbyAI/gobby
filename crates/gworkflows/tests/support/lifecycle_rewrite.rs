//! Red 9b: test-owned mirrors of the pair-5 injected seams and scripted, inert fixtures.
//! Nothing here executes a handler, a command or a read; every seam records and returns a
//! scripted value.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::route_family::BoxFut;
use gobby_workflows::definitions::{Delivery, RuleDefinitionBody};
use gobby_workflows::engine::driver::{DriverError, DriverOutcome, PassProject};
use gobby_workflows::engine::pass::{Outcome, PassOutcome};
use gobby_workflows::event::{HookDecision, HookEventType, HookResponse};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::driver_cases::{
    BlockGate, DeferredProxyHook, DriverLifecycle, LifecycleContext, PassMode, PassResult,
    PassRunner,
};
use crate::lifecycle_fixtures::{self, Observers, ScriptedObservers, hook};

/// Agent and step tool enforcement on the current input (core.py:552-558, :746-752).
pub trait ToolEnforcement: Send + Sync {
    fn agent<'a>(
        &'a self,
        data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
        base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DriverError>>;
    fn step<'a>(
        &'a self,
        data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DriverError>>;
}

/// The deferred proxy-hook outcome: unchanged, the changed tool input, or a denial.
#[derive(Debug, Clone, PartialEq)]
pub enum ProxyResult {
    Unchanged,
    Changed(Map<String, Value>),
    Block(Box<HookResponse>),
}

pub trait ProxyHooks: Send + Sync {
    fn run<'a>(
        &'a self,
        hooks: &'a [DeferredProxyHook],
        data: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum EnforcementCall {
    Agent {
        tool_input: Value,
        base_merge_write: bool,
    },
    Step {
        tool_input: Value,
    },
}

/// Stands in for a synthetic definition whose block list names Edit and Write: it declines
/// those tools unless the driver-set admission is present. Everything else is admitted.
#[derive(Default)]
pub struct RecordingEnforcement {
    calls: Mutex<Vec<EnforcementCall>>,
}

pub const ENFORCEMENT_REASON: &str = "Fixture definition declines this tool";

impl RecordingEnforcement {
    pub fn calls(&self) -> Vec<EnforcementCall> {
        self.calls
            .lock()
            .expect("fixture enforcement calls")
            .clone()
    }
}

fn tool_input(data: &Map<String, Value>) -> Value {
    data.get("tool_input").cloned().unwrap_or(Value::Null)
}

impl ToolEnforcement for RecordingEnforcement {
    fn agent<'a>(
        &'a self,
        data: &'a Map<String, Value>,
        _variables: &'a Map<String, Value>,
        base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DriverError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("fixture enforcement calls")
                .push(EnforcementCall::Agent {
                    tool_input: tool_input(data),
                    base_merge_write,
                });
            let listed = matches!(
                data.get("tool_name").and_then(Value::as_str),
                Some("Edit" | "Write")
            );
            Ok((listed && !base_merge_write).then(|| HookResponse {
                decision: HookDecision::Block,
                reason: Some(ENFORCEMENT_REASON.into()),
                ..Default::default()
            }))
        })
    }

    fn step<'a>(
        &'a self,
        data: &'a Map<String, Value>,
        _variables: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DriverError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("fixture enforcement calls")
                .push(EnforcementCall::Step {
                    tool_input: tool_input(data),
                });
            Ok(None)
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProxyCall {
    pub hooks: Vec<String>,
    pub tool_input: Value,
}

/// A scripted deferred proxy hook result; it runs no handler.
pub struct ScriptedProxy {
    pub result: ProxyResult,
    calls: Mutex<Vec<ProxyCall>>,
}

impl ScriptedProxy {
    pub fn new(result: ProxyResult) -> Self {
        Self {
            result,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn calls(&self) -> Vec<ProxyCall> {
        self.calls.lock().expect("fixture proxy calls").clone()
    }
}

impl ProxyHooks for ScriptedProxy {
    fn run<'a>(
        &'a self,
        hooks: &'a [DeferredProxyHook],
        data: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("fixture proxy calls")
                .push(ProxyCall {
                    hooks: hooks.iter().map(|hook| hook.rule_name.clone()).collect(),
                    tool_input: tool_input(data),
                });
            Ok(self.result.clone())
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PassCall {
    pub mode: PassMode,
    pub tool_input: Value,
}

/// Returns its scripted results in call order and records each call's mode and input.
#[derive(Default)]
pub struct ScriptedPasses {
    pub results: VecDeque<PassResult>,
    pub calls: Vec<PassCall>,
}

impl ScriptedPasses {
    pub fn new(results: impl IntoIterator<Item = PassResult>) -> Self {
        Self {
            results: results.into_iter().collect(),
            calls: Vec::new(),
        }
    }
}

impl PassRunner for ScriptedPasses {
    fn evaluate<'a>(
        &'a mut self,
        _triggers: &'a [gobby_workflows::definitions::RuleTriggerEvent],
        data: &'a Map<String, Value>,
        _variables: &'a Map<String, Value>,
        _facts: &'a Map<String, Value>,
        mode: PassMode,
    ) -> BoxFut<'a, Result<PassResult, DriverError>> {
        Box::pin(async move {
            self.calls.push(PassCall {
                mode,
                tool_input: tool_input(data),
            });
            self.results
                .pop_front()
                .ok_or(DriverError::InputUnavailable)
        })
    }
}

pub fn proxy_hook() -> DeferredProxyHook {
    let body = RuleDefinitionBody::parse(&json!({
        "event": "before_tool",
        "effects": [{"type": "proxy_hook", "handler": "fixture-handler"}],
    }))
    .expect("synthetic proxy definition");
    DeferredProxyHook {
        rule_id: Uuid::from_u128(901),
        rule_name: "fixture-proxy".into(),
        effect: body.effects[0].clone(),
    }
}

pub fn gate(name: &str, reason: &str) -> BlockGate {
    BlockGate {
        rule_name: name.into(),
        reason: reason.into(),
        acknowledge_variable: None,
        delivery: Delivery::Eager,
        recovery_when: None,
    }
}

/// A full pass that matched: optional declarative rewrite, deferred proxy hooks, gates.
pub fn pass(
    modified_input: Option<Map<String, Value>>,
    proxy_hooks: Vec<DeferredProxyHook>,
    gates: Vec<BlockGate>,
) -> PassResult {
    let mut response = HookResponse::default();
    response.add_context([("fixture-pass".into(), "first pass note".into())], false);
    let outcome = if !gates.is_empty() {
        response.decision = HookDecision::Block;
        response.reason = Some(
            gates
                .iter()
                .map(|gate| {
                    format!(
                        "Rule enforced by Gobby: [{}]\n{}",
                        gate.rule_name, gate.reason
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        );
        Outcome::Block
    } else if modified_input.is_some() {
        Outcome::Mutating
    } else {
        Outcome::MatchedAllow
    };
    response.modified_input = modified_input;
    PassResult {
        pass: PassOutcome {
            outcome,
            response,
            matched: vec![Uuid::from_u128(1)],
            audit_order: vec![Uuid::from_u128(1)],
            eager_changes: Map::new(),
        },
        proxy_hooks,
        gates,
    }
}

/// The block-only replay result: gates only, no response effects of its own.
pub fn replay(gates: Vec<BlockGate>) -> PassResult {
    PassResult {
        gates,
        ..PassResult::from(PassOutcome {
            outcome: Outcome::ZeroMatch,
            response: HookResponse::default(),
            matched: Vec::new(),
            audit_order: Vec::new(),
            eager_changes: Map::new(),
        })
    }
}

pub fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("fixture object")
}

/// The engine process that owns a pending edit/write mark (event_utils.py:159-190).
pub trait ProcessIdentity: Send + Sync {
    fn token(&self) -> String;
}

pub struct FixedProcess(pub &'static str);

impl ProcessIdentity for FixedProcess {
    fn token(&self) -> String {
        self.0.into()
    }
}

/// The default seam admits every tool; a test that needs a decline injects
/// `RecordingEnforcement`.
struct AdmitAll;

impl ToolEnforcement for AdmitAll {
    fn agent<'a>(
        &'a self,
        _data: &'a Map<String, Value>,
        _variables: &'a Map<String, Value>,
        _base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    fn step<'a>(
        &'a self,
        _data: &'a Map<String, Value>,
        _variables: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DriverError>> {
        Box::pin(async { Ok(None) })
    }
}

/// Every constructor-injected pair-5 seam; none has a production default.
pub struct Seams {
    pub observers: Arc<dyn Observers>,
    pub enforcement: Arc<dyn ToolEnforcement>,
    pub proxies: Arc<dyn ProxyHooks>,
    pub process: Arc<dyn ProcessIdentity>,
}

impl Default for Seams {
    fn default() -> Self {
        Self {
            observers: Arc::new(ScriptedObservers::default()),
            enforcement: Arc::new(AdmitAll),
            proxies: Arc::new(ScriptedProxy::new(ProxyResult::Unchanged)),
            process: Arc::new(FixedProcess("fixture-process-a")),
        }
    }
}

/// Green binds the native lifecycle with these constructor-injected seams.
pub fn subject(seams: Seams) -> impl DriverLifecycle {
    lifecycle_fixtures::subject(seams.observers)
}

/// One event from a rewrite-capable provider over the given variable snapshot.
pub async fn run_event(
    lifecycle: &impl DriverLifecycle,
    kind: HookEventType,
    data: Value,
    variables: &Map<String, Value>,
    base_merge_write: bool,
    pass: &mut ScriptedPasses,
) -> Result<DriverOutcome, DriverError> {
    let mut event = hook(kind);
    event.data = object(data);
    lifecycle
        .run(
            LifecycleContext {
                event: &event,
                session_id: Some(Uuid::from_u128(502)),
                project: PassProject::GlobalOnly,
                variables,
                can_rewrite_input: true,
                is_spawned_agent: false,
                deadline: Instant::now() + Duration::from_secs(5),
                base_merge_write,
            },
            pass,
        )
        .await
}

pub async fn run_before_tool(
    lifecycle: &impl DriverLifecycle,
    data: Value,
    base_merge_write: bool,
    pass: &mut ScriptedPasses,
) -> Result<DriverOutcome, DriverError> {
    let variables = Map::new();
    run_event(
        lifecycle,
        HookEventType::BeforeTool,
        data,
        &variables,
        base_merge_write,
        pass,
    )
    .await
}
