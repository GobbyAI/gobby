//! The native lifecycle's pair-5 injected seams with scripted, inert fixtures.
//! Nothing here executes a handler, a command or a read; every seam records and returns a
//! scripted value.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::route_family::BoxFut;
use gobby_workflows::condition::value::Value as ConditionValue;
use gobby_workflows::condition::{Args, HelperError};
use gobby_workflows::definitions::{Delivery, RuleDefinitionBody};
use gobby_workflows::engine::driver::{DriverError, DriverOutcome, PassProject};
use gobby_workflows::engine::pass::{
    BlockGate, CheckoutHelpers, DeferredProxyHook, Outcome, PassOutcome,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, HookResponse};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::driver_cases::{DriverLifecycle, LifecycleContext, PassMode, PassRunner};
use crate::lifecycle_fixtures::{Observers, ScriptedObservers, hook};

pub use gobby_workflows::engine::lifecycle::{
    DenialRecord, EnforcementDenial, EnforcementInput, NativeLifecycle, ProcessIdentity,
    ProxyContext, ProxyHooks, ProxyResult, StepVerdict, ToolEnforcement,
};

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
        input: EnforcementInput<'a>,
        base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("fixture enforcement calls")
                .push(EnforcementCall::Agent {
                    tool_input: tool_input(input.data),
                    base_merge_write,
                });
            let listed = matches!(
                input.data.get("tool_name").and_then(Value::as_str),
                Some("Edit" | "Write")
            );
            Ok((listed && !base_merge_write).then(|| EnforcementDenial {
                rule_name: "fixture-enforcement",
                reason: ENFORCEMENT_REASON.into(),
                record: DenialRecord::default(),
            }))
        })
    }

    fn step<'a>(
        &'a self,
        input: EnforcementInput<'a>,
        _checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("fixture enforcement calls")
                .push(EnforcementCall::Step {
                    tool_input: tool_input(input.data),
                });
            Ok(StepVerdict::default())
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
        _context: ProxyContext<'a>,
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

/// Checkout helpers that answer every call with true.
#[derive(Default)]
struct LentCheckout;

impl CheckoutHelpers for LentCheckout {
    fn call(
        &mut self,
        _project_id: Option<Uuid>,
        _project_path: Option<&str>,
        _variables: &Map<String, Value>,
        _name: &str,
        _args: Args,
    ) -> Result<ConditionValue, HelperError> {
        Ok(ConditionValue::Bool(true))
    }
}

/// Returns its scripted results in call order and records each call's mode, input and variables.
/// It lends checkout helpers.
#[derive(Default)]
pub struct ScriptedPasses {
    pub results: VecDeque<PassOutcome>,
    pub calls: Vec<PassCall>,
    pub variables: Vec<Map<String, Value>>,
    checkout: LentCheckout,
}

impl ScriptedPasses {
    pub fn new(results: impl IntoIterator<Item = PassOutcome>) -> Self {
        Self {
            results: results.into_iter().collect(),
            ..Self::default()
        }
    }
}

impl PassRunner for ScriptedPasses {
    fn checkout(&mut self) -> Option<&mut dyn CheckoutHelpers> {
        Some(&mut self.checkout)
    }

    fn evaluate<'a>(
        &'a mut self,
        _triggers: &'a [gobby_workflows::definitions::RuleTriggerEvent],
        data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
        _facts: &'a Map<String, Value>,
        mode: PassMode,
    ) -> BoxFut<'a, Result<PassOutcome, DriverError>> {
        Box::pin(async move {
            self.variables.push(variables.clone());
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
        condition: None,
        acknowledge_variable: None,
        delivery: Delivery::Eager,
        recovery_when: None,
        retry_limit: false,
    }
}

/// A full pass that matched: optional declarative rewrite, deferred proxy hooks, gates.
pub fn pass(
    modified_input: Option<Map<String, Value>>,
    proxy_hooks: Vec<DeferredProxyHook>,
    gates: Vec<BlockGate>,
) -> PassOutcome {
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
    PassOutcome {
        tool_scope: None,
        outcome,
        response,
        matched: vec![Uuid::from_u128(1)],
        audit_order: vec![Uuid::from_u128(1)],
        eager_changes: Map::new(),
        receipt_variables: Map::new(),
        proxy_hooks,
        gates,
    }
}

/// The block-only replay result: gates only, no response effects of its own.
pub fn replay(gates: Vec<BlockGate>) -> PassOutcome {
    PassOutcome {
        tool_scope: None,
        outcome: Outcome::ZeroMatch,
        response: HookResponse::default(),
        matched: Vec::new(),
        audit_order: Vec::new(),
        eager_changes: Map::new(),
        receipt_variables: Map::new(),
        proxy_hooks: Vec::new(),
        gates,
    }
}

pub fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("fixture object")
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
        _input: EnforcementInput<'a>,
        _base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    fn step<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        Box::pin(async { Ok(StepVerdict::default()) })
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

/// The native lifecycle over these constructor-injected seams.
pub fn subject(seams: Seams) -> NativeLifecycle {
    NativeLifecycle::new(
        seams.observers,
        seams.enforcement,
        seams.proxies,
        seams.process,
    )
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
                tool_classes: &ToolClassPolicy::default(),
                variables,
                can_rewrite_input: true,
                supports_model_context: false,
                is_spawned_agent: false,
                deadline: Instant::now() + Duration::from_secs(5),
                base_merge_write,
                base_merge_git_step: false,
                config: Default::default(),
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
