//! The early before-tool retry-limit lane (core.py:296-304; blocked_tool_recovery.py:269-294).
//! After the retry charge and the edit-write arm, the retry_limit rules run alone, block effects
//! only, ahead of agent and step enforcement and the pass. A gate ends the event as a retry-limit
//! block: the armed mark settles and the recorded original block stays (evaluation.py:385, 493).
//! Otherwise the full pass and its replay leave those rules out. Synthetic rules only.

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::route_family::BoxFut;
use gobby_workflows::definitions::{RuleTriggerEvent, StoredRule};
use gobby_workflows::engine::driver::{DriverError, DriverOutcome, PassProject, RuleDriver};
use gobby_workflows::engine::pass::{BlockGate, CheckoutHelpers, Outcome, PassOutcome};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use driver_cases::{
    Admission, DriverLifecycle, LifecycleContext, ObserveNote, PassMode, PassRunner, Probe,
};
use lifecycle_fixtures::hook;
use lifecycle_rewrite::{
    ENFORCEMENT_REASON, EnforcementCall, RecordingEnforcement, ScriptedPasses, Seams, gate, object,
    pass,
};

const RETRY_REASON: &str = "Rule enforced by Gobby: [fixture-retry]\nfixture retry stop";

fn retry_gate() -> BlockGate {
    BlockGate {
        retry_limit: true,
        ..gate("fixture-retry", "fixture retry stop")
    }
}

fn edit() -> Value {
    json!({
        "tool_name": "Edit",
        "canonical_tool_kind": "write",
        "tool_input": {"file_path": "/fixture/a.txt"},
    })
}

/// Scripted passes with a scripted retry lane that records the variables it was asked on.
struct LanePasses {
    inner: ScriptedPasses,
    retry: Vec<BlockGate>,
    lane: Vec<Map<String, Value>>,
}

impl LanePasses {
    fn new(retry: Vec<BlockGate>, results: Vec<PassOutcome>) -> Self {
        Self {
            inner: ScriptedPasses::new(results),
            retry,
            lane: Vec::new(),
        }
    }

    fn modes(&self) -> Vec<PassMode> {
        self.inner.calls.iter().map(|call| call.mode).collect()
    }
}

impl PassRunner for LanePasses {
    fn checkout(&mut self) -> Option<&mut dyn CheckoutHelpers> {
        self.inner.checkout()
    }

    fn retry_limit<'a>(
        &'a mut self,
        _triggers: &'a [RuleTriggerEvent],
        _data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
        _facts: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<Vec<BlockGate>, DriverError>> {
        self.lane.push(variables.clone());
        let gates = self.retry.clone();
        Box::pin(async move { Ok(gates) })
    }

    fn evaluate<'a>(
        &'a mut self,
        triggers: &'a [RuleTriggerEvent],
        data: &'a Map<String, Value>,
        variables: &'a Map<String, Value>,
        facts: &'a Map<String, Value>,
        mode: PassMode,
    ) -> BoxFut<'a, Result<PassOutcome, DriverError>> {
        self.inner.evaluate(triggers, data, variables, facts, mode)
    }
}

async fn run(
    seams: Seams,
    kind: HookEventType,
    data: Value,
    variables: &Map<String, Value>,
    passes: &mut LanePasses,
) -> DriverOutcome {
    let lifecycle = lifecycle_rewrite::subject(seams);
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
                base_merge_write: false,
                base_merge_git_step: false,
                config: Default::default(),
            },
            passes,
        )
        .await
        .expect("completed fixture event")
}

/// A retry gate ends the event before agent and step enforcement and before any pass.
#[tokio::test]
async fn a_retry_gate_preempts_enforcement_and_the_pass() {
    let enforcement = Arc::new(RecordingEnforcement::default());
    let mut passes = LanePasses::new(vec![retry_gate()], vec![pass(None, Vec::new(), Vec::new())]);
    let outcome = run(
        Seams {
            enforcement: enforcement.clone(),
            ..Seams::default()
        },
        HookEventType::BeforeTool,
        edit(),
        &Map::new(),
        &mut passes,
    )
    .await;
    assert_eq!(passes.lane.len(), 1, "one retry lane");
    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert_eq!(outcome.response.reason.as_deref(), Some(RETRY_REASON));
    assert_ne!(outcome.response.reason.as_deref(), Some(ENFORCEMENT_REASON));
    assert_eq!(enforcement.calls(), Vec::<EnforcementCall>::new());
    assert!(passes.modes().is_empty(), "no pass ran");
    assert!(
        outcome.response.context.is_none(),
        "no sibling rule effect rode the block"
    );
}

/// The escalation is not an original block: the recorded block stays, the armed edit-write
/// mark settles, and the repeat is still charged.
#[tokio::test]
async fn the_retry_block_keeps_the_recorded_block_and_settles_the_mark() {
    let prior = object(json!({
        "_last_blocked_tool": "Edit",
        "_last_blocked_rule_name": "fixture-prior",
        "_last_blocked_reason": "fixture prior reason",
        "_last_blocked_recovery_conditions": ["variables['fixture_never']"],
    }));
    let mut passes = LanePasses::new(vec![retry_gate()], vec![pass(None, Vec::new(), Vec::new())]);
    let outcome = run(
        Seams::default(),
        HookEventType::BeforeTool,
        edit(),
        &prior,
        &mut passes,
    )
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Block);
    let mut after = prior.clone();
    after.extend(outcome.eager_changes.clone());
    for key in [
        "_last_blocked_tool",
        "_last_blocked_rule_name",
        "_last_blocked_reason",
        "_last_blocked_recovery_conditions",
    ] {
        assert_eq!(after.get(key), prior.get(key), "{key} kept");
    }
    assert_eq!(after.get("consecutive_tool_blocks"), Some(&json!(1)));
    assert_eq!(after.get("edit_write_pending"), Some(&json!(false)));
    assert!(!after.contains_key("edit_write_pending_process"));
    let lane = passes.lane.first().expect("the lane ran");
    assert_eq!(
        lane.get("consecutive_tool_blocks"),
        Some(&json!(1)),
        "the lane reads the charged repeat"
    );
    assert_eq!(lane.get("edit_write_pending"), Some(&json!(true)));
}

/// With no retry gate every later lane runs as before.
#[tokio::test]
async fn without_a_retry_gate_enforcement_and_the_pass_run() {
    let enforcement = Arc::new(RecordingEnforcement::default());
    let mut passes = LanePasses::new(Vec::new(), vec![pass(None, Vec::new(), Vec::new())]);
    let outcome = run(
        Seams {
            enforcement: enforcement.clone(),
            ..Seams::default()
        },
        HookEventType::BeforeTool,
        json!({"tool_name": "Read", "tool_input": {"file_path": "/fixture/a.txt"}}),
        &Map::new(),
        &mut passes,
    )
    .await;
    assert_eq!(passes.lane.len(), 1, "one retry lane");
    assert_eq!(enforcement.calls().len(), 2, "agent then step");
    assert_eq!(passes.modes(), vec![PassMode::Full]);
    assert_eq!(outcome.response.decision, HookDecision::Allow);
}

/// Only a before-tool event has a retry lane.
#[tokio::test]
async fn other_events_have_no_retry_lane() {
    for kind in [
        HookEventType::AfterTool,
        HookEventType::Stop,
        HookEventType::BeforeAgent,
    ] {
        let mut passes =
            LanePasses::new(vec![retry_gate()], vec![pass(None, Vec::new(), Vec::new())]);
        let outcome = run(Seams::default(), kind, edit(), &Map::new(), &mut passes).await;
        assert!(passes.lane.is_empty(), "{kind:?}: no retry lane");
        assert_eq!(passes.modes(), vec![PassMode::Full], "{kind:?}");
        assert_ne!(
            outcome.response.reason.as_deref(),
            Some(RETRY_REASON),
            "{kind:?}"
        );
    }
}

fn row(id: u128, name: &str, priority: i32, definition: Value) -> StoredRule {
    StoredRule {
        id: Uuid::from_u128(id),
        project_id: None,
        name: name.into(),
        priority,
        definition: Some(definition),
        tags: Vec::new(),
        source: "installed".into(),
    }
}

/// A retry_limit rule with a sibling variable effect, and an ordinary block rule.
fn rows() -> Vec<StoredRule> {
    vec![
        row(
            11,
            "fixture-retry",
            10,
            json!({"event": "before_tool", "mandatory": true, "retry_limit": true, "effects": [
                {"type": "set_variable", "variable": "fixture_retry_seen", "value": true},
                {"type": "block", "reason": "Retry sample"},
            ]}),
        ),
        row(
            12,
            "fixture-ordinary",
            20,
            json!({"event": "before_tool", "mandatory": true, "effects": [
                {"type": "block", "reason": "Ordinary sample"},
            ]}),
        ),
    ]
}

/// Calls the runner's retry lane once and blocks on what it returns.
#[derive(Default)]
struct LaneOnly {
    gates: Mutex<Vec<BlockGate>>,
}

impl DriverLifecycle for LaneOnly {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let gates = pass
                .retry_limit(
                    &[RuleTriggerEvent::BeforeTool],
                    &context.event.data,
                    context.variables,
                    &Map::new(),
                )
                .await?;
            let mut response = HookResponse::default();
            if let Some(gate) = gates.first() {
                // The lifecycle's gate header, so the audit names the gate it rendered.
                response.decision = HookDecision::Block;
                response.reason = Some(format!(
                    "Rule enforced by Gobby: [{}]\n{}",
                    gate.rule_name, gate.reason
                ));
            }
            *self.gates.lock().expect("fixture lane gates") = gates;
            Ok(DriverOutcome {
                response,
                eager_changes: Map::new(),
                staged_effects: Default::default(),
                outcome: Outcome::ZeroMatch,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

async fn drive(lifecycle: Arc<dyn DriverLifecycle>, probe: Arc<Probe>) -> DriverOutcome {
    let driver = driver_cases::subject(rows(), probe, lifecycle);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut event = driver_cases::event(SessionSource::Codex);
    event.event_type = HookEventType::BeforeTool;
    event.data.insert("tool_name".into(), json!("Read"));
    let mut admission = Admission(0);
    driver
        .evaluate(driver_cases::input(
            &mut event,
            Some(Uuid::from_u128(503)),
            &classes,
            &mut admission,
        ))
        .await
        .expect("completed fixture event")
}

/// The runner's lane answers the retry_limit rules alone, block effects only, and audits them.
#[tokio::test]
async fn the_runner_lane_runs_only_retry_limit_rules() {
    let probe = Arc::new(Probe::default());
    let lane = Arc::new(LaneOnly::default());
    let outcome = drive(lane.clone(), probe.clone()).await;
    let gates = lane.gates.lock().expect("fixture lane gates").clone();
    let named: Vec<_> = gates
        .iter()
        .map(|gate| {
            (
                gate.rule_name.as_str(),
                gate.reason.as_str(),
                gate.retry_limit,
            )
        })
        .collect();
    assert_eq!(named, [("fixture-retry", "Retry sample", true)]);
    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert_eq!(
        probe.block_audit.lock().expect("audit rows").as_slice(),
        [("fixture-retry".to_owned(), "-".to_owned())]
    );
}

/// The full pass and its block-only replay leave the retry_limit rules to their lane.
#[tokio::test]
async fn the_full_pass_and_replay_leave_retry_limit_rules_out() {
    for mode in [PassMode::Full, PassMode::BlockEffectsOnly] {
        let probe = Arc::new(Probe::default());
        let lifecycle = Arc::new(ObserveNote {
            triggers: vec![RuleTriggerEvent::BeforeTool],
            mode,
            ..ObserveNote::standard(probe.clone())
        });
        let outcome = drive(lifecycle, probe.clone()).await;
        let reason = outcome.response.reason.clone().unwrap_or_default();
        assert!(reason.contains("[fixture-ordinary]"), "{mode:?}: {reason}");
        assert!(!reason.contains("fixture-retry"), "{mode:?}: {reason}");
        assert!(
            !outcome.eager_changes.contains_key("fixture_retry_seen"),
            "{mode:?}: no retry rule effect"
        );
        let audited: Vec<_> = probe
            .block_audit
            .lock()
            .expect("audit rows")
            .iter()
            .map(|(rule, _)| rule.clone())
            .collect();
        assert_eq!(audited, ["fixture-ordinary"], "{mode:?}");
    }
}
