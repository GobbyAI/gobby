//! Inline `mcp_call` through the host port and late delivery of cached results
//! (effects.py:141-240, mcp_injections.py, d9bd4195fd), with synthetic rules and a scripted port.

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;
#[path = "support/step_state_fixtures.rs"]
pub mod step_state_fixtures;
mod support;

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_workflows::condition::value::Value as ConditionValue;
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::definitions::{
    DefinitionsUnavailable, Delivery, RuleDefinitionBody, RuleTriggerEvent, StoredRule,
};
use gobby_workflows::engine::compiled::{
    CompiledRuleSource, CompiledRules, FunctionNames, RevisionVector, rule_functions,
};
use gobby_workflows::engine::mcp_injection_cache::{
    InlineMcp, InlineMcpCall, InlineMcpOutcome, LateMcpResult,
};
use gobby_workflows::engine::pass::{
    HelperContext, HelperHost, Outcome, PassDriver, PassInput, PassOutcome,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const SERVER: &str = "fixture-server";

/// A scripted port: outcomes by tool, the calls it saw, and a late queue it drains on take.
#[derive(Default)]
struct ScriptedMcp {
    cached_tools: Vec<&'static str>,
    outcomes: Vec<(&'static str, InlineMcpOutcome)>,
    calls: Mutex<Vec<InlineMcpCall>>,
    late: Mutex<Vec<LateMcpResult>>,
    takes: AtomicUsize,
    ticks: AtomicUsize,
}

impl ScriptedMcp {
    fn dispatched(&self) -> Vec<InlineMcpCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl InlineMcp for ScriptedMcp {
    fn cached(&self, call: &InlineMcpCall) -> bool {
        self.cached_tools.contains(&call.tool.as_str())
    }

    fn dispatch<'a>(&'a self, call: &'a InlineMcpCall) -> BoxFut<'a, InlineMcpOutcome> {
        self.calls.lock().unwrap().push(call.clone());
        let outcome = self
            .outcomes
            .iter()
            .find(|(tool, _)| *tool == call.tool)
            .map(|(_, outcome)| outcome.clone())
            .unwrap_or_else(|| InlineMcpOutcome::Failed("unscripted".into()));
        Box::pin(async move { outcome })
    }

    fn format<'a>(
        &'a self,
        _server: &'a str,
        tool: &'a str,
        result: &'a Value,
    ) -> BoxFut<'a, Result<Option<String>, String>> {
        let text = format!("{tool} said {result}");
        Box::pin(async move { Ok(Some(text)) })
    }

    fn take_late(&self) -> BoxFut<'_, Vec<LateMcpResult>> {
        self.takes.fetch_add(1, Ordering::SeqCst);
        let late = std::mem::take(&mut *self.late.lock().unwrap());
        Box::pin(async move { late })
    }
}

struct Host(Option<Arc<ScriptedMcp>>);

/// A template helper whose every evaluation the port's `ticks` counts.
const TICK: &str = "fixture_tick";

impl HelperHost for Host {
    fn has_function(&self, name: &str) -> bool {
        name == TICK
    }

    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        Err(HelperError::UnavailableReader)
    }

    fn inline_mcp(&self) -> Option<&dyn InlineMcp> {
        self.0.as_deref().map(|port| port as &dyn InlineMcp)
    }

    fn call<'a>(&'a self, _: HelperContext<'a>, name: &'a str, _: Args) -> HelperFuture<'a> {
        let result = match (name, &self.0) {
            (TICK, Some(port)) => {
                port.ticks.fetch_add(1, Ordering::SeqCst);
                ConditionValue::from_json(&json!("tick")).map_err(|_| HelperError::Exception)
            }
            _ => Err(HelperError::Exception),
        };
        Box::pin(async move { result })
    }
}

struct Rows(Vec<StoredRule>);

impl CompiledRuleSource for Rows {
    fn revisions(
        &self,
    ) -> impl Future<Output = Result<RevisionVector, DefinitionsUnavailable>> + Send {
        std::future::ready(Ok(RevisionVector {
            rules: 1,
            agents: 2,
            step_workflows: 3,
        }))
    }

    fn load(
        &self,
        _triggers: &[RuleTriggerEvent],
        _project_id: Option<Uuid>,
    ) -> impl Future<Output = Result<Vec<StoredRule>, DefinitionsUnavailable>> + Send {
        std::future::ready(Ok(self.0.clone()))
    }
}

fn rule(id: u128, name: &str, effects: Value) -> StoredRule {
    let definition = json!({"event": "before_tool", "mandatory": true, "effects": effects});
    RuleDefinitionBody::parse(&definition).unwrap_or_else(|error| panic!("{name}: {error}"));
    StoredRule {
        id: Uuid::from_u128(id),
        project_id: None,
        name: name.to_owned(),
        priority: id as i32,
        definition: Some(definition),
        tags: Vec::new(),
        source: "installed".to_owned(),
    }
}

fn call(tool: &str, extra: Value) -> Value {
    let mut effect = json!({"type": "mcp_call", "server": SERVER, "tool": tool});
    effect
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    effect
}

async fn run(rows: Vec<StoredRule>, port: Option<Arc<ScriptedMcp>>) -> PassOutcome {
    let functions: FunctionNames = Arc::new(rule_functions);
    let driver = PassDriver::new(CompiledRules::new(functions, Arc::new(Templates::new())));
    let host = Host(port);
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
    let data = json!({"tool_name": "Read", "tool_input": {"file_path": "/fixture/a.txt"}});
    let variables = json!({"fixture_value": "seen"});
    let input = PassInput {
        triggers: &[RuleTriggerEvent::BeforeTool],
        event_type: "before_tool",
        project_id: None,
        project_path: None,
        data: data.as_object().unwrap(),
        metadata: &Map::new(),
        variables: variables.as_object().unwrap(),
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &host,
        path_host: None,
        can_rewrite_input: false,
    };
    driver
        .evaluate(&Rows(rows), &input, &mut reads, None, None)
        .await
        .expect("the pass runs")
}

fn expected_call(id: u128, rule_name: &str, tool: &str) -> InlineMcpCall {
    InlineMcpCall {
        rule_id: Uuid::from_u128(id),
        rule_name: rule_name.into(),
        server: SERVER.into(),
        tool: tool.into(),
        arguments: Map::new(),
        background: false,
        block_on_failure: false,
        block_on_success: false,
        timeout_seconds: None,
        success_variable: None,
        delivery: Delivery::Eager,
    }
}

#[tokio::test]
async fn an_inline_success_writes_its_variable_stages_its_receipt_and_injects() {
    let port = Arc::new(ScriptedMcp {
        outcomes: vec![("probe", InlineMcpOutcome::Succeeded(json!({"count": 2})))],
        ..Default::default()
    });
    let rows = vec![rule(
        1,
        "fixture-inline",
        json!([call(
            "probe",
            json!({
                "arguments": {"query": "{{ variables.fixture_value }}", "nested": {"keep": "{{ x }}"}},
                "inject_result": true,
                "timeout_seconds": 2.5,
                "success_variable": "fixture_probe_ok",
                "delivery": "on_receipt",
            })
        )]),
    )];

    let outcome = run(rows, Some(port.clone())).await;

    let mut expected = expected_call(1, "fixture-inline", "probe");
    expected.arguments = json!({"query": "seen", "nested": {"keep": "{{ x }}"}})
        .as_object()
        .unwrap()
        .clone();
    expected.timeout_seconds = Some(2.5);
    expected.success_variable = Some("fixture_probe_ok".into());
    expected.delivery = Delivery::OnReceipt;
    assert_eq!(port.dispatched(), vec![expected]);
    assert_eq!(
        outcome.eager_changes.get("fixture_probe_ok"),
        Some(&json!(true))
    );
    assert_eq!(
        outcome.receipt_variables.get("fixture_probe_ok"),
        Some(&json!(true))
    );
    assert_eq!(
        outcome.response.context_parts,
        vec![(
            format!("mcp:{SERVER}/probe"),
            r#"probe said {"count":2}"#.to_owned()
        )]
    );
    assert_eq!(outcome.response.metadata.get("mcp_calls"), None);
    assert_eq!(outcome.outcome, Outcome::MatchedAllow);
}

#[tokio::test]
async fn a_failed_inline_call_publishes_no_receipt_and_blocks_only_on_request() {
    let port = Arc::new(ScriptedMcp {
        outcomes: vec![
            ("probe", InlineMcpOutcome::Failed("boom".into())),
            (
                "heal",
                InlineMcpOutcome::Failed("timed out after 2.5s".into()),
            ),
        ],
        ..Default::default()
    });
    let rows = vec![rule(
        1,
        "fixture-failing",
        json!([
            call(
                "probe",
                json!({
                    "inject_result": true,
                    "success_variable": "fixture_probe_ok",
                    "delivery": "on_receipt",
                })
            ),
            call(
                "heal",
                json!({
                    "inject_result": true,
                    "block_on_failure": true,
                    "success_variable": "fixture_heal_ok",
                })
            ),
        ]),
    )];

    let outcome = run(rows, Some(port.clone())).await;

    assert_eq!(port.dispatched().len(), 2, "both calls run inline");
    assert_eq!(outcome.outcome, Outcome::Block);
    let reasons: Vec<_> = outcome
        .gates
        .iter()
        .map(|gate| (gate.rule_name.as_str(), gate.reason.as_str()))
        .collect();
    assert_eq!(
        reasons,
        vec![(
            "fixture-failing",
            "Auto-heal prerequisite failed: fixture-server/heal: timed out after 2.5s"
        )]
    );
    for name in ["fixture_probe_ok", "fixture_heal_ok"] {
        assert_eq!(outcome.eager_changes.get(name), None, "{name}");
        assert_eq!(outcome.receipt_variables.get(name), None, "{name}");
    }
    assert!(outcome.response.context_parts.is_empty());
}

#[tokio::test]
async fn block_on_success_intercepts_after_writing_its_variable_and_context() {
    let port = Arc::new(ScriptedMcp {
        outcomes: vec![("guard", InlineMcpOutcome::Succeeded(json!("stop here")))],
        ..Default::default()
    });
    let rows = vec![rule(
        1,
        "fixture-guard",
        json!([call(
            "guard",
            json!({
                "inject_result": true,
                "block_on_success": true,
                "success_variable": "fixture_guard_ok",
            })
        )]),
    )];

    let outcome = run(rows, Some(port.clone())).await;

    assert_eq!(port.dispatched().len(), 1);
    assert_eq!(outcome.outcome, Outcome::Block);
    assert_eq!(outcome.gates.len(), 1);
    assert_eq!(
        outcome.gates[0].reason,
        "Intercepted by fixture-server/guard — see context below."
    );
    assert_eq!(
        outcome.eager_changes.get("fixture_guard_ok"),
        Some(&json!(true))
    );
    assert_eq!(outcome.receipt_variables.get("fixture_guard_ok"), None);
    assert_eq!(
        outcome.response.context_parts,
        vec![(
            format!("mcp:{SERVER}/guard"),
            r#"guard said "stop here""#.to_owned()
        )]
    );
}

#[tokio::test]
async fn calls_defer_without_a_port_or_inline_eligibility() {
    let effects = json!([
        call(
            "probe",
            json!({"inject_result": true, "success_variable": "fixture_probe_ok"})
        ),
        call("quiet", json!({})),
        call("later", json!({"inject_result": true, "background": true})),
        call("pooled", json!({"inject_result": true, "background": true})),
    ]);
    let descriptor = |tool: &str, inject: bool, background: bool| {
        json!({
            "server": SERVER, "tool": tool, "arguments": {}, "background": background,
            "inject_result": inject, "block_on_failure": false, "block_on_success": false,
        })
    };

    // No port: every call is deferred and nothing is written (pair 8's contract).
    let unbound = run(vec![rule(1, "fixture-defer", effects.clone())], None).await;
    assert_eq!(
        unbound.response.metadata.get("mcp_calls"),
        Some(&json!([
            descriptor("probe", true, false),
            descriptor("quiet", false, false),
            descriptor("later", true, true),
            descriptor("pooled", true, true),
        ]))
    );
    assert_eq!(unbound.eager_changes.get("fixture_probe_ok"), None);

    // A bound port runs inject_result calls that are foreground or cached; the rest defer.
    let port = Arc::new(ScriptedMcp {
        cached_tools: vec!["pooled"],
        outcomes: vec![
            ("probe", InlineMcpOutcome::Succeeded(json!(null))),
            ("pooled", InlineMcpOutcome::Succeeded(json!(null))),
        ],
        ..Default::default()
    });
    let bound = run(vec![rule(1, "fixture-defer", effects)], Some(port.clone())).await;
    let tools: Vec<_> = port
        .dispatched()
        .into_iter()
        .map(|call| call.tool)
        .collect();
    assert_eq!(tools, vec!["probe", "pooled"]);
    assert_eq!(
        bound.response.metadata.get("mcp_calls"),
        Some(&json!([
            descriptor("quiet", false, false),
            descriptor("later", true, true),
        ]))
    );
    assert_eq!(
        bound.eager_changes.get("fixture_probe_ok"),
        Some(&json!(true))
    );
    assert!(
        bound.response.context_parts.is_empty(),
        "a null result injects nothing"
    );
}

#[tokio::test]
async fn a_declined_background_call_renders_its_arguments_once() {
    // The host lends a port but does not cache this call, so it defers.
    let port = Arc::new(ScriptedMcp::default());
    let rows = vec![rule(
        1,
        "fixture-defer",
        json!([call(
            "later",
            json!({
                "arguments": {"query": "{{ fixture_tick() }}"},
                "inject_result": true,
                "background": true,
            })
        )]),
    )];

    let outcome = run(rows, Some(port.clone())).await;

    assert_eq!(port.ticks.load(Ordering::SeqCst), 1);
    assert!(port.dispatched().is_empty());
    assert_eq!(
        outcome.response.metadata.get("mcp_calls"),
        Some(&json!([{
            "server": SERVER, "tool": "later", "arguments": {"query": "tick"},
            "background": true, "inject_result": true,
            "block_on_failure": false, "block_on_success": false,
        }]))
    );
}

#[tokio::test]
async fn a_pending_cached_call_publishes_nothing_inline() {
    let port = Arc::new(ScriptedMcp {
        cached_tools: vec!["recall"],
        outcomes: vec![("recall", InlineMcpOutcome::Pending)],
        ..Default::default()
    });
    let rows = vec![rule(
        1,
        "fixture-recall",
        json!([call(
            "recall",
            json!({
                "inject_result": true,
                "success_variable": "fixture_recall_ok",
                "delivery": "on_receipt",
            })
        )]),
    )];

    let outcome = run(rows, Some(port.clone())).await;

    assert_eq!(port.dispatched().len(), 1);
    assert_eq!(outcome.response.metadata.get("mcp_calls"), None);
    assert_eq!(outcome.eager_changes.get("fixture_recall_ok"), None);
    assert_eq!(outcome.receipt_variables.get("fixture_recall_ok"), None);
    assert!(outcome.response.context_parts.is_empty());
    assert_eq!(outcome.outcome, Outcome::MatchedAllow);
}

#[tokio::test]
async fn an_on_receipt_success_keeps_its_receipt_when_a_later_rule_blocks() {
    let port = Arc::new(ScriptedMcp {
        outcomes: vec![("probe", InlineMcpOutcome::Succeeded(json!({"count": 2})))],
        ..Default::default()
    });
    let rows = vec![
        rule(
            1,
            "fixture-inline",
            json!([call(
                "probe",
                json!({
                    "inject_result": true,
                    "success_variable": "fixture_probe_ok",
                    "delivery": "on_receipt",
                })
            )]),
        ),
        rule(
            2,
            "fixture-block",
            json!([{"type": "block", "reason": "fixture stop"}]),
        ),
    ];

    let outcome = run(rows, Some(port.clone())).await;

    // The call already ran, so its receipt stands, as in Python.
    assert_eq!(port.dispatched().len(), 1);
    assert_eq!(outcome.outcome, Outcome::Block);
    assert_eq!(
        outcome.eager_changes.get("fixture_probe_ok"),
        Some(&json!(true))
    );
    assert_eq!(
        outcome.receipt_variables.get("fixture_probe_ok"),
        Some(&json!(true))
    );
}

#[tokio::test]
async fn a_reserved_success_variable_from_an_ordinary_rule_writes_nothing() {
    let port = Arc::new(ScriptedMcp {
        outcomes: vec![("probe", InlineMcpOutcome::Succeeded(json!({"count": 2})))],
        ..Default::default()
    });
    // An installed rule without the internal tag may not write a reserved name.
    let rows = vec![rule(
        1,
        "fixture-inline",
        json!([call(
            "probe",
            json!({
                "inject_result": true,
                "success_variable": "enforce_fixture_probe",
                "delivery": "on_receipt",
            })
        )]),
    )];

    let outcome = run(rows, Some(port.clone())).await;

    let mut expected = expected_call(1, "fixture-inline", "probe");
    expected.delivery = Delivery::OnReceipt;
    assert_eq!(port.dispatched(), vec![expected]);
    assert_eq!(outcome.eager_changes.get("enforce_fixture_probe"), None);
    assert_eq!(outcome.receipt_variables.get("enforce_fixture_probe"), None);
    assert_eq!(
        outcome.response.context_parts,
        vec![(
            format!("mcp:{SERVER}/probe"),
            r#"probe said {"count":2}"#.to_owned()
        )]
    );
}

/// An inline call's success variable may not be an edit ledger, whichever way it is delivered.
#[tokio::test]
async fn an_ordinary_inline_call_cannot_write_the_edit_ledgers() {
    let mut written = Vec::new();
    for name in [
        "task_edited_checkout_hashes",
        "task_edited_checkout_times",
        "task_live_edit_starts",
        "task_edited_file_times",
        "task_edited_file_checkouts_history",
        "task_edited_file_checkouts_history_started_at",
        "session_edited_files",
        "task_edited_files",
        "fixture_probe_ok",
    ] {
        for delivery in [json!({}), json!({"delivery": "on_receipt"})] {
            let port = Arc::new(ScriptedMcp {
                outcomes: vec![("probe", InlineMcpOutcome::Succeeded(json!({"count": 2})))],
                ..Default::default()
            });
            let mut extra = json!({"inject_result": true, "success_variable": name});
            extra
                .as_object_mut()
                .unwrap()
                .extend(delivery.as_object().unwrap().clone());
            let rows = vec![rule(1, "fixture-inline", json!([call("probe", extra)]))];

            let outcome = run(rows, Some(port.clone())).await;

            assert_eq!(port.dispatched().len(), 1, "{name}");
            if outcome.eager_changes.contains_key(name)
                || outcome.receipt_variables.contains_key(name)
            {
                written.push((name, delivery));
            }
        }
    }
    // Only the control, by both deliveries.
    assert_eq!(
        written,
        [
            ("fixture_probe_ok", json!({})),
            ("fixture_probe_ok", json!({"delivery": "on_receipt"})),
        ]
    );
}

/// Late delivery at the lifecycle: only after the final allow, on a hook with model context,
/// once, and never in the block-only replay (mcp_injections.py:267-301, core.py:641, 750).
mod late {
    use std::time::{Duration, Instant};

    use gobby_workflows::engine::driver::{DriverError, DriverOutcome, PassProject};
    use gobby_workflows::engine::pass::CheckoutHelpers;
    use gobby_workflows::event::{HookDecision, HookEventType, HookResponse, SessionSource};

    use super::*;
    use crate::driver_cases::{DriverLifecycle, LifecycleContext, PassMode, PassRunner, event};
    use crate::lifecycle_rewrite::{
        NativeLifecycle, ProxyResult, RecordingEnforcement, ScriptedPasses, ScriptedProxy, Seams,
        gate, object, pass, proxy_hook, replay, subject,
    };

    const RECEIPT: &str = "fixture_recall_ok";

    /// Scripted passes that lend the port.
    struct LatePasses {
        passes: ScriptedPasses,
        port: Arc<ScriptedMcp>,
    }

    impl PassRunner for LatePasses {
        fn checkout(&mut self) -> Option<&mut dyn CheckoutHelpers> {
            self.passes.checkout()
        }

        fn inline_mcp(&self) -> Option<&dyn InlineMcp> {
            Some(self.port.as_ref())
        }

        fn evaluate<'a>(
            &'a mut self,
            triggers: &'a [RuleTriggerEvent],
            data: &'a Map<String, Value>,
            variables: &'a Map<String, Value>,
            facts: &'a Map<String, Value>,
            mode: PassMode,
        ) -> BoxFut<'a, Result<PassOutcome, DriverError>> {
            self.passes.evaluate(triggers, data, variables, facts, mode)
        }
    }

    /// A port holding one late on_receipt result.
    fn queued() -> Arc<ScriptedMcp> {
        let mut call = expected_call(7, "fixture-recall", "recall");
        call.success_variable = Some(RECEIPT.into());
        call.delivery = Delivery::OnReceipt;
        let port = Arc::new(ScriptedMcp::default());
        port.late.lock().unwrap().push(LateMcpResult {
            call,
            result: json!(["lesson"]),
        });
        port
    }

    fn passes(port: &Arc<ScriptedMcp>, results: Vec<PassOutcome>) -> LatePasses {
        LatePasses {
            passes: ScriptedPasses::new(results),
            port: port.clone(),
        }
    }

    fn allow() -> PassOutcome {
        pass(None, Vec::new(), Vec::new())
    }

    fn read() -> Value {
        json!({"tool_name": "Read", "tool_input": {"file_path": "/fixture/a.txt"}})
    }

    fn bash() -> Value {
        json!({"tool_name": "Bash", "tool_input": {"command": "fixture-a"}})
    }

    fn rewriting() -> Seams {
        Seams {
            proxies: Arc::new(ScriptedProxy::new(ProxyResult::Changed(object(
                json!({"command": "fixture-b"}),
            )))),
            ..Seams::default()
        }
    }

    async fn run_hook(
        lifecycle: &NativeLifecycle,
        kind: HookEventType,
        data: Value,
        variables: Value,
        model_context: bool,
        runner: &mut LatePasses,
    ) -> DriverOutcome {
        let hook = gobby_workflows::event::HookEvent {
            event_type: kind,
            data: object(data),
            ..event(SessionSource::Claude)
        };
        lifecycle
            .run(
                LifecycleContext {
                    event: &hook,
                    session_id: Some(Uuid::from_u128(503)),
                    project: PassProject::GlobalOnly,
                    tool_classes: &ToolClassPolicy::default(),
                    variables: &object(variables),
                    can_rewrite_input: true,
                    supports_model_context: model_context,
                    is_spawned_agent: false,
                    deadline: Instant::now() + Duration::from_secs(5),
                    base_merge_write: false,
                    base_merge_git_step: false,
                    config: Default::default(),
                },
                runner,
            )
            .await
            .expect("the lifecycle runs")
    }

    fn delivered() -> (String, String) {
        (
            format!("mcp:{SERVER}/recall"),
            r#"recall said ["lesson"]"#.to_owned(),
        )
    }

    fn first_pass_note() -> (String, String) {
        ("fixture-pass".to_owned(), "first pass note".to_owned())
    }

    #[tokio::test]
    async fn an_allowed_hook_with_model_context_delivers_late_results_once() {
        let port = queued();
        let lifecycle = subject(Seams::default());
        let mut runner = passes(&port, vec![allow(), allow()]);

        let first = run_hook(
            &lifecycle,
            HookEventType::BeforeTool,
            read(),
            json!({}),
            true,
            &mut runner,
        )
        .await;

        assert_eq!(port.takes.load(Ordering::SeqCst), 1);
        assert!(port.late.lock().unwrap().is_empty());
        assert_eq!(first.response.decision, HookDecision::Allow);
        assert_eq!(
            first.response.context_parts,
            vec![first_pass_note(), delivered()]
        );
        assert_eq!(first.eager_changes.get(RECEIPT), Some(&json!(true)));
        assert_eq!(
            first.staged_effects.session_variables,
            Some(json!({RECEIPT: true}))
        );

        // Taken once: the next allowed hook delivers nothing more.
        let again = run_hook(
            &lifecycle,
            HookEventType::BeforeTool,
            read(),
            json!({}),
            true,
            &mut runner,
        )
        .await;
        assert_eq!(port.takes.load(Ordering::SeqCst), 2);
        assert_eq!(again.response.context_parts, vec![first_pass_note()]);
        assert_eq!(again.eager_changes.get(RECEIPT), None);
        assert_eq!(again.staged_effects.session_variables, None);
    }

    #[tokio::test]
    async fn a_replayed_allow_delivers_once_after_the_replay() {
        let port = queued();
        let lifecycle = subject(rewriting());
        let mut runner = passes(
            &port,
            vec![
                pass(None, vec![proxy_hook()], Vec::new()),
                replay(Vec::new()),
            ],
        );

        let outcome = run_hook(
            &lifecycle,
            HookEventType::BeforeTool,
            bash(),
            json!({}),
            true,
            &mut runner,
        )
        .await;

        let modes = runner
            .passes
            .calls
            .iter()
            .map(|call| call.mode)
            .collect::<Vec<_>>();
        assert_eq!(modes, vec![PassMode::Full, PassMode::BlockEffectsOnly]);
        assert_eq!(outcome.response.decision, HookDecision::Allow);
        assert_eq!(port.takes.load(Ordering::SeqCst), 1);
        assert_eq!(
            outcome.response.context_parts,
            vec![first_pass_note(), delivered()]
        );
        assert_eq!(
            outcome.staged_effects.session_variables,
            Some(json!({RECEIPT: true}))
        );
    }

    #[tokio::test]
    async fn a_blocked_hook_or_one_without_model_context_leaves_late_results_queued() {
        let proxy_block = HookResponse {
            decision: HookDecision::Block,
            reason: Some("fixture proxy stop".into()),
            ..Default::default()
        };
        // Name, seams, hook, data, variables, model context, scripted passes.
        type Case = (
            &'static str,
            Seams,
            HookEventType,
            Value,
            Value,
            bool,
            Vec<PassOutcome>,
        );
        let cases: Vec<Case> = vec![
            (
                "no model context",
                Seams::default(),
                HookEventType::BeforeTool,
                read(),
                json!({}),
                false,
                vec![allow()],
            ),
            (
                "rule gate",
                Seams::default(),
                HookEventType::BeforeTool,
                read(),
                json!({}),
                true,
                vec![pass(
                    None,
                    Vec::new(),
                    vec![gate("fixture-gate", "fixture stop")],
                )],
            ),
            (
                "stop override",
                Seams::default(),
                HookEventType::Stop,
                json!({}),
                json!({"tool_block_pending": true}),
                true,
                vec![allow()],
            ),
            (
                "proxy block",
                Seams {
                    proxies: Arc::new(ScriptedProxy::new(ProxyResult::Block(Box::new(
                        proxy_block,
                    )))),
                    ..Seams::default()
                },
                HookEventType::BeforeTool,
                bash(),
                json!({}),
                true,
                vec![pass(None, vec![proxy_hook()], Vec::new())],
            ),
            (
                "enforcement block",
                Seams {
                    enforcement: Arc::new(RecordingEnforcement::default()),
                    ..Seams::default()
                },
                HookEventType::BeforeTool,
                json!({"tool_name": "Edit", "tool_input": {"file_path": "/fixture/a.txt"}}),
                json!({}),
                true,
                Vec::new(),
            ),
            (
                "replay gate",
                rewriting(),
                HookEventType::BeforeTool,
                bash(),
                json!({}),
                true,
                vec![
                    pass(None, vec![proxy_hook()], Vec::new()),
                    replay(vec![gate("fixture-replay-gate", "fixture stop")]),
                ],
            ),
        ];
        for (name, seams, kind, data, variables, model_context, results) in cases {
            let port = queued();
            let lifecycle = subject(seams);
            let mut runner = passes(&port, results);

            let outcome = run_hook(
                &lifecycle,
                kind,
                data,
                variables,
                model_context,
                &mut runner,
            )
            .await;

            let expected = if model_context {
                HookDecision::Block
            } else {
                HookDecision::Allow
            };
            assert_eq!(outcome.response.decision, expected, "{name}");
            assert_eq!(port.takes.load(Ordering::SeqCst), 0, "{name}");
            assert_eq!(port.late.lock().unwrap().len(), 1, "{name}");
            assert!(
                !outcome.response.context_parts.contains(&delivered()),
                "{name}"
            );
            assert_eq!(outcome.eager_changes.get(RECEIPT), None, "{name}");
            assert_eq!(outcome.staged_effects.session_variables, None, "{name}");
        }
    }
}

/// The production driver's port: a factory bound once answers each delivery's own port, which its
/// pass and its late delivery share.
mod driver_port {
    use std::time::{Duration, Instant};

    use gobby_workflows::engine::driver::{
        BlockingBudget, DriverInput, DriverOutcome, PassProject, RuleDriver,
    };
    use gobby_workflows::engine::native_driver::InlineMcpDelivery;
    use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, SessionSource};

    use super::*;
    use crate::driver_cases::{self, Admission, Probe, event, input};
    use crate::lifecycle_rewrite::{Seams, object, subject};

    const SESSION: Uuid = Uuid::from_u128(503);

    /// The port a factory answers, shared with the row that reads its calls.
    struct SharedMcp(Arc<ScriptedMcp>);

    impl InlineMcp for SharedMcp {
        fn cached(&self, call: &InlineMcpCall) -> bool {
            self.0.cached(call)
        }

        fn dispatch<'a>(&'a self, call: &'a InlineMcpCall) -> BoxFut<'a, InlineMcpOutcome> {
            self.0.dispatch(call)
        }

        fn format<'a>(
            &'a self,
            server: &'a str,
            tool: &'a str,
            result: &'a Value,
        ) -> BoxFut<'a, Result<Option<String>, String>> {
            self.0.format(server, tool, result)
        }

        fn take_late(&self) -> BoxFut<'_, Vec<LateMcpResult>> {
            self.0.take_late()
        }
    }

    /// One allowed Read before-tool delivery of `project` with model context, whose payload
    /// names another session and project, through the production driver over `open`.
    async fn deliver(
        project: PassProject,
        deadline: Instant,
        open: impl Fn(InlineMcpDelivery) -> Option<Box<dyn InlineMcp>> + Send + Sync + 'static,
    ) -> DriverOutcome {
        deliver_through(&driver(open), project, deadline, None).await
    }

    fn driver(
        open: impl Fn(InlineMcpDelivery) -> Option<Box<dyn InlineMcp>> + Send + Sync + 'static,
    ) -> impl RuleDriver {
        let rows = vec![rule(
            1,
            "fixture-inline",
            json!([call("probe", json!({"inject_result": true}))]),
        )];
        driver_cases::subject(
            rows,
            Arc::new(Probe::default()),
            Arc::new(subject(Seams::default())),
        )
        .with_inline_mcp(open)
    }

    async fn deliver_through(
        driver: &impl RuleDriver,
        project: PassProject,
        deadline: Instant,
        budget: Option<&BlockingBudget>,
    ) -> DriverOutcome {
        let classes = ToolClassPolicy::default();
        let mut hook = HookEvent {
            event_type: HookEventType::BeforeTool,
            data: object(json!({
                "tool_name": "Read",
                "tool_input": {"file_path": "/fixture/a.txt"},
                "session_id": Uuid::from_u128(666),
                "project_id": Uuid::from_u128(667),
            })),
            project_id: Some(Uuid::from_u128(667).to_string()),
            ..event(SessionSource::Claude)
        };
        let mut admission = Admission(0);
        driver
            .evaluate_within(
                DriverInput {
                    supports_model_context: true,
                    project,
                    deadline,
                    ..input(&mut hook, Some(SESSION), &classes, &mut admission)
                },
                budget,
            )
            .await
            .expect("the driver answers")
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn a_rule_with_two_gates_writes_one_block_metric() {
        use gobby_workflows::engine::native_driver::HubDriverStore;

        let Some(db) = crate::support::migrated_database() else {
            return;
        };
        crate::step_state_fixtures::seed_step_fixture(db.url(), SESSION);
        let pool = crate::support::fixture_pool(db.url());
        let port = Arc::new(ScriptedMcp {
            outcomes: vec![("guard", InlineMcpOutcome::Succeeded(json!("fixture")))],
            ..Default::default()
        });
        let effects = json!([
            call("guard", json!({"block_on_success": true, "inject_result": true})),
            {"type": "block", "reason": "Fixture deferred block"},
        ]);
        let lent = Arc::clone(&port);
        let driver = driver_cases::subject_with_store(
            vec![rule(1, "fixture-multi-gate", effects)],
            Arc::new(Probe::default()),
            Arc::new(subject(Seams::default())),
            HubDriverStore::new(&pool),
        )
        .with_inline_mcp(move |_| Some(Box::new(SharedMcp(Arc::clone(&lent)))));
        crate::support::fixture_runtime().block_on(async {
            let outcome = deliver_through(&driver, PassProject::GlobalOnly, soon(), None).await;
            assert_eq!(outcome.response.decision, HookDecision::Block);
            assert_eq!(port.dispatched().len(), 1);
            let client = pool.get().await.expect("fixture client");
            let audit = client
                .query_one(
                    "SELECT count(*) FROM workflow_audit_log WHERE rule_id = 'fixture-multi-gate'",
                    &[],
                )
                .await
                .expect("read the two audited gates");
            assert_eq!(audit.get::<_, i64>(0), 2);
            let metric = client
                .query_one(
                    "SELECT count(*) FROM metrics_events WHERE event_type = 'rule_eval' \
                     AND result = 'block' AND name = 'fixture-multi-gate'",
                    &[],
                )
                .await
                .expect("read the blocked rule metrics");
            assert_eq!(metric.get::<_, i64>(0), 1, "one metric for both gates");
        });
    }

    #[tokio::test]
    async fn a_bound_factorys_port_runs_the_call_and_delivers_late_results() {
        let port = Arc::new(ScriptedMcp {
            outcomes: vec![("probe", InlineMcpOutcome::Succeeded(json!({"count": 2})))],
            late: Mutex::new(vec![LateMcpResult {
                call: expected_call(7, "fixture-recall", "recall"),
                result: json!(["lesson"]),
            }]),
            ..Default::default()
        });
        let lent = port.clone();

        let outcome = deliver(PassProject::GlobalOnly, soon(), move |_| {
            Some(Box::new(SharedMcp(lent.clone())))
        })
        .await;

        assert_eq!(
            port.dispatched(),
            vec![expected_call(1, "fixture-inline", "probe")]
        );
        assert_eq!(outcome.response.decision, HookDecision::Allow);
        assert_eq!(outcome.response.metadata.get("mcp_calls"), None);
        assert_eq!(
            outcome.response.context_parts,
            vec![
                (
                    format!("mcp:{SERVER}/probe"),
                    r#"probe said {"count":2}"#.to_owned()
                ),
                (
                    format!("mcp:{SERVER}/recall"),
                    r#"recall said ["lesson"]"#.to_owned()
                ),
            ]
        );
        assert_eq!(port.takes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_factory_is_asked_once_per_delivery_with_its_admitted_facts() {
        let project = PassProject::Project(Uuid::from_u128(45));
        let deadline = soon();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();

        deliver(project, deadline, move |delivery| {
            log.lock().unwrap().push(delivery);
            Some(Box::new(SharedMcp(Arc::new(ScriptedMcp::default()))))
        })
        .await;

        assert_eq!(
            *asked.lock().unwrap(),
            vec![InlineMcpDelivery {
                session_id: Some(SESSION),
                binding: Some(driver_cases::step_binding(SESSION)),
                project,
                checkout_origin: EpochScope::Local,
                deadline,
                prompt: None,
                project_path: None,
            }]
        );
    }

    /// Guard: a factory that answers no port leaves the call deferred, as an unbound driver does.
    #[tokio::test]
    async fn a_factory_that_answers_no_port_defers_the_call() {
        let outcome = deliver(PassProject::GlobalOnly, soon(), |_| None).await;

        assert_eq!(
            outcome.response.metadata.get("mcp_calls"),
            Some(&json!([{
                "server": SERVER, "tool": "probe", "arguments": {}, "background": false,
                "inject_result": true, "block_on_failure": false, "block_on_success": false,
            }]))
        );
    }

    /// A port whose call holds the session's turn for a while.
    struct SlowMcp(ScriptedMcp);

    const HELD: Duration = Duration::from_millis(300);

    impl InlineMcp for SlowMcp {
        fn cached(&self, call: &InlineMcpCall) -> bool {
            self.0.cached(call)
        }

        fn dispatch<'a>(&'a self, call: &'a InlineMcpCall) -> BoxFut<'a, InlineMcpOutcome> {
            Box::pin(async move {
                tokio::time::sleep(HELD).await;
                self.0.dispatch(call).await
            })
        }

        fn format<'a>(
            &'a self,
            server: &'a str,
            tool: &'a str,
            result: &'a Value,
        ) -> BoxFut<'a, Result<Option<String>, String>> {
            self.0.format(server, tool, result)
        }

        fn take_late(&self) -> BoxFut<'_, Vec<LateMcpResult>> {
            self.0.take_late()
        }
    }

    /// The deadlines a driver's factory is given, in delivery order.
    fn recorded() -> (Arc<Mutex<Vec<Instant>>>, impl RuleDriver) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let driver = driver(move |delivery| {
            log.lock().unwrap().push(delivery.deadline);
            Some(Box::new(SlowMcp(ScriptedMcp {
                outcomes: vec![("probe", InlineMcpOutcome::Succeeded(json!({})))],
                ..Default::default()
            })))
        });
        (asked, driver)
    }

    /// hook_manager.py:384: an inline call stops at the hook's shared budget, and an extension
    /// never carries it past the hook's own deadline.
    #[tokio::test]
    async fn the_port_stops_at_the_shared_budget_and_never_past_the_hooks_deadline() {
        let (asked, driver) = recorded();
        let project = PassProject::GlobalOnly;
        let started = Instant::now();
        let late = started + Duration::from_secs(60);
        let budget = BlockingBudget::starting(started);

        deliver_through(&driver, project, late, Some(&budget)).await;
        let shared = budget.instant(late);
        assert!(shared < late);
        assert_eq!(asked.lock().unwrap().pop(), Some(shared));

        budget.extend(Duration::from_secs(600));
        let deadline = soon();
        deliver_through(&driver, project, deadline, Some(&budget)).await;
        let capped = budget.instant(deadline);
        assert!(capped < deadline);
        // The driver reads the default rule config: the deadline side wins, less its reserve.
        let reserve =
            gobby_workflows::engine::eval_context::RuleConfig::default().blocking_call_reserve;
        assert_eq!(capped, deadline - reserve);
        assert_eq!(asked.lock().unwrap().pop(), Some(capped));
    }

    /// hooks.py:306-313: the wait for the session's turn spends none of the budget.
    #[tokio::test]
    async fn the_wait_for_the_sessions_turn_extends_the_budget() {
        let (asked, driver) = recorded();
        let project = PassProject::GlobalOnly;
        let started = Instant::now();
        let late = started + Duration::from_secs(60);
        let first = BlockingBudget::starting(started);
        let second = BlockingBudget::starting(started);

        tokio::join!(
            deliver_through(&driver, project, late, Some(&first)),
            deliver_through(&driver, project, late, Some(&second)),
        );

        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        // The second waited through the whole of the first one's call.
        assert!(
            asked[1] >= asked[0] + HELD / 2,
            "{asked:?} from {started:?}"
        );
    }
}

/// A request's capture after one of its guarded transactions was refused: the serve pool's
/// lifetime ended while the hook ran. The pool is never connected; a revoked pool refuses before
/// its checkout.
async fn refused_capture() -> gobby_core::postgres_pool::FenceCapture {
    use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
    let pool = Pool::build(
        "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-workflows-refused-capture".into(),
            acquire_timeout: std::time::Duration::from_secs(1),
        },
    )
    .expect("an unconnected pool")
    .with_fence(gobby_core::write_fence::WriteFence::new(
        "fenceflag0000001",
        1,
    ));
    pool.revoke_fence();
    let capture = pool.capture_fence();
    let refused: Result<(), TransactionError> = capture
        .clone()
        .scope(pool.transaction(None, async |_| Ok(())))
        .await;
    assert!(refused.is_err(), "the revoked pool refuses");
    capture
}

/// RED 5163 F15: once a guarded write of the hook was refused, the pass starts no rule tool
/// call, inline or queued, because a replay runs the whole hook again. FAILS at RED: the port is
/// called and the queued call is listed.
#[tokio::test]
async fn a_refused_hook_starts_no_rule_tool_call() {
    let port = Arc::new(ScriptedMcp::default());
    let effects = json!([
        call("probe", json!({"inject_result": true})),
        call("quiet", json!({})),
    ]);
    let rows = vec![rule(1, "fixture-refused-call", effects)];
    let outcome = refused_capture()
        .await
        .scope(run(rows, Some(Arc::clone(&port))))
        .await;

    assert!(port.dispatched().is_empty(), "no inline call starts");
    assert_eq!(
        outcome.response.metadata.get("mcp_calls"),
        None,
        "no call is queued"
    );
}
