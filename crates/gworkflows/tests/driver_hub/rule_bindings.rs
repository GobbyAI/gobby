//! Names the native pass binds for every rule, as Python's evaluation context does
//! (workflows/engine/templating.py:255-290 and engine/evaluation.py:560-583): `block_state`,
//! `source` and `event.source`, and the found-work facts on a turn end. A condition or
//! template that fails names its rule and error kind in the log, and nothing else.

use std::io::Write;
use std::sync::{Arc, Mutex};

use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{DriverInput, DriverOutcome, PassProject, RuleDriver};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{Seams, subject as lifecycle};

const SESSION: Uuid = Uuid::from_u128(0x0c0_2717);
const REASON: &str = "Fixture rule matched";

fn rule(name: &str, event: &str, when: &str, reason: &str) -> StoredRule {
    StoredRule {
        name: name.into(),
        definition: Some(json!({
            "event": event,
            "mandatory": true,
            "when": when,
            "effects": [{"type": "block", "reason": reason}],
        })),
        ..note_row()
    }
}

struct Delivery {
    kind: HookEventType,
    source: SessionSource,
    data: Map<String, Value>,
    variables: Map<String, Value>,
    session: Option<Uuid>,
}

impl Delivery {
    fn tool(source: SessionSource, data: Value, variables: Value) -> Self {
        Self {
            kind: HookEventType::BeforeTool,
            source,
            data: data.as_object().cloned().expect("object data"),
            variables: variables.as_object().cloned().expect("object variables"),
            session: Some(SESSION),
        }
    }

    async fn deliver(self, rules: Vec<StoredRule>) -> DriverOutcome {
        let probe = Arc::new(Probe::default());
        probe
            .persisted
            .lock()
            .expect("fixture variables")
            .extend(self.variables);
        let driver = subject(rules, probe, Arc::new(lifecycle(Seams::default())));
        let mut hook = event(self.source);
        hook.event_type = self.kind;
        hook.data = self.data;
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut admission = Admission::default();
        let input = DriverInput {
            project: PassProject::GlobalOnly,
            ..input(&mut hook, self.session, &classes, &mut admission)
        };
        let outcome = driver
            .evaluate(input)
            .await
            .expect("complete the admitted fixture delivery");
        assert_eq!(admission.0, 1, "the driver releases the admission slot");
        outcome
    }
}

fn tool_data() -> Value {
    json!({"tool_name": "fixture-tool", "tool_input": {"command": "fixture"}})
}

/// Whether the delivery blocked with the fixture reason. Production prefixes every block
/// reason with the header `Rule enforced by Gobby: [<rule>]`, so only the tail is compared.
fn blocked_with_reason(outcome: &DriverOutcome) -> bool {
    outcome.response.decision == HookDecision::Block
        && outcome
            .response
            .reason
            .as_deref()
            .is_some_and(|reason| reason.ends_with(REASON))
}

// --- D1: block_state -------------------------------------------------------------------

const BLOCK_STATE_GATE: &str = "block_state.get('consecutive_tool_blocks', 0) >= 2";

#[tokio::test]
async fn block_state_reads_the_session_block_scope() {
    let gate = || {
        rule(
            "fixture-block-state",
            "before_tool",
            BLOCK_STATE_GATE,
            REASON,
        )
    };
    let repeated = Delivery::tool(
        SessionSource::Claude,
        tool_data(),
        json!({"consecutive_tool_blocks": 3}),
    )
    .deliver(vec![gate()])
    .await;
    assert!(
        blocked_with_reason(&repeated),
        "blocked with the fixture reason: {:?}",
        repeated.response.reason
    );

    let fresh = Delivery::tool(
        SessionSource::Claude,
        tool_data(),
        json!({"consecutive_tool_blocks": 0}),
    )
    .deliver(vec![gate()])
    .await;
    assert_eq!(
        fresh.response.decision,
        HookDecision::Allow,
        "an empty block scope binds block_state, so the gate reads 0: {:?}",
        fresh.response.reason
    );
}

#[tokio::test]
async fn a_session_variable_cannot_shadow_the_bound_block_state() {
    for shadow in [
        json!({"consecutive_tool_blocks": 0, "block_state": {"consecutive_tool_blocks": 9}}),
        json!({
            "consecutive_tool_blocks": 0,
            "_last_blocked_scopes": {"fixture-other-agent": {"consecutive_tool_blocks": 9}},
        }),
    ] {
        let outcome = Delivery::tool(SessionSource::Claude, tool_data(), shadow.clone())
            .deliver(vec![rule(
                "fixture-block-state",
                "before_tool",
                BLOCK_STATE_GATE,
                REASON,
            )])
            .await;
        assert_eq!(
            outcome.response.decision,
            HookDecision::Allow,
            "{shadow} replaced this context's block scope: {:?}",
            outcome.response.reason
        );
    }
}

// --- D2: found-work facts on a turn end -----------------------------------------------

const FOUND_WORK_GATE: &str = "found_work_shirk or found_work_shirk_confirmed or terminal_validation_failure \
     or terminal_validation_failure_commands or unclaimed_found_work \
     or unclaimed_found_work_tasks";

fn turn_end(kind: HookEventType, session: Option<Uuid>) -> Delivery {
    Delivery {
        kind,
        source: SessionSource::Claude,
        data: Map::new(),
        variables: Map::new(),
        session,
    }
}

#[tokio::test]
async fn an_unbound_turn_end_reads_the_found_work_defaults() {
    for (kind, trigger) in [
        (HookEventType::Stop, "turn_end"),
        (HookEventType::AfterAgent, "after_agent"),
    ] {
        let outcome = turn_end(kind, None)
            .deliver(vec![rule(
                "fixture-found-work",
                trigger,
                FOUND_WORK_GATE,
                REASON,
            )])
            .await;
        assert_eq!(
            outcome.response.decision,
            HookDecision::Allow,
            "{kind:?} without a session binds the six defaults (hooks.py:747-752): {:?}",
            outcome.response.reason
        );
    }
}

/// A bound turn end with no lent Stop analysis cannot answer the facts, so they stay unknown
/// and the block rule fails closed (ruling addendum r1, A1). The host-read failure row is
/// `stop_analysis::unavailable_stop_analysis_leaves_facts_unknown_and_does_not_cache`.
#[tokio::test]
async fn a_bound_turn_end_without_stop_analysis_fails_closed() {
    let outcome = turn_end(HookEventType::Stop, Some(SESSION))
        .deliver(vec![rule(
            "fixture-found-work",
            "turn_end",
            FOUND_WORK_GATE,
            REASON,
        )])
        .await;
    assert!(
        blocked_with_reason(&outcome),
        "blocked with the fixture reason: {:?}",
        outcome.response.reason
    );
}

// --- F6: wait facts on a turn end ------------------------------------------------------

/// One gate per wait fact, each true only on that fact's default (False, False, False, None).
const WAIT_GATES: [&str; 4] = [
    "not has_durable_stop_wait()",
    "_has_active_agent_wait == False",
    "_has_active_coordination_wait == False",
    "_active_coordination_wait_count is None",
];

/// A turn end with no session reads Python's four wait defaults (core.py:351-354, :396-399).
/// Each fact gets its own delivery, so no `or` short-circuit hides an unbound one: every gate
/// evaluates without error and blocks on its default rather than failing closed on an unknown.
#[tokio::test]
async fn an_unbound_turn_end_reads_the_wait_defaults() {
    for (kind, trigger) in [
        (HookEventType::Stop, "turn_end"),
        (HookEventType::AfterAgent, "after_agent"),
    ] {
        for gate in WAIT_GATES {
            let (outcome, log) = logged_delivery(
                turn_end(kind, None),
                vec![rule("fixture-wait", trigger, gate, REASON)],
            )
            .await;
            assert!(
                blocked_with_reason(&outcome),
                "{kind:?} {gate}: {:?}",
                outcome.response.reason
            );
            assert!(
                !log.contains("rule condition failed"),
                "{kind:?} without a session binds `{gate}` to its default: {log}"
            );
        }
    }
}

/// A bound turn end with no lent host keeps the wait facts unknown, so a block rule that reads
/// them fails closed.
#[tokio::test]
async fn a_bound_turn_end_without_the_wait_host_fails_closed() {
    let (outcome, log) = logged_delivery(
        turn_end(HookEventType::Stop, Some(SESSION)),
        vec![rule(
            "fixture-wait",
            "turn_end",
            "has_durable_stop_wait()",
            REASON,
        )],
    )
    .await;
    assert!(
        blocked_with_reason(&outcome),
        "{:?}",
        outcome.response.reason
    );
    assert!(log.contains("rule condition failed"), "{log}");
}

// --- E4: source ------------------------------------------------------------------------

#[tokio::test]
async fn source_and_event_source_bind_the_admitted_session_source() {
    let claims_pipeline = json!({
        "tool_name": "fixture-tool",
        "tool_input": {"command": "fixture"},
        "source": "pipeline",
    });
    for (when, expected) in [
        ("source != 'claude'", HookDecision::Allow),
        ("event.source != 'claude'", HookDecision::Allow),
        (
            "source == 'claude' and event.source == 'claude'",
            HookDecision::Block,
        ),
    ] {
        let outcome = Delivery::tool(SessionSource::Claude, claims_pipeline.clone(), json!({}))
            .deliver(vec![rule("fixture-source", "before_tool", when, REASON)])
            .await;
        assert_eq!(
            outcome.response.decision, expected,
            "{when}: {:?}",
            outcome.response.reason
        );
    }
}

#[tokio::test]
async fn only_an_admitted_pipeline_session_takes_the_pipeline_exemption() {
    let gate = || {
        rule(
            "fixture-pipeline-exempt",
            "before_tool",
            "source != 'pipeline'",
            REASON,
        )
    };
    let pipeline = Delivery::tool(SessionSource::Pipeline, tool_data(), json!({}))
        .deliver(vec![gate()])
        .await;
    assert_eq!(
        pipeline.response.decision,
        HookDecision::Allow,
        "a pipeline session is exempt: {:?}",
        pipeline.response.reason
    );

    // A seat controls its payload; a claimed source never grants the exemption.
    let claimed = json!({
        "tool_name": "fixture-tool",
        "tool_input": {"command": "fixture"},
        "source": "pipeline",
    });
    let spoofed = Delivery::tool(SessionSource::Claude, claimed, json!({}))
        .deliver(vec![gate()])
        .await;
    assert!(
        blocked_with_reason(&spoofed),
        "a claimed source is blocked with the fixture reason: {:?}",
        spoofed.response.reason
    );
}

// --- Criterion 3: failed conditions and templates name their rule ----------------------

const INPUT_SENTINEL: &str = "fixture-input-sentinel-91c2";
const VARIABLE_SENTINEL: &str = "fixture-variable-sentinel-55d1";

#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("captured log")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CapturedLog {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("captured log")).into_owned()
    }
}

async fn logged(rules: Vec<StoredRule>) -> (DriverOutcome, String) {
    let delivery = Delivery::tool(
        SessionSource::Claude,
        json!({"tool_name": "fixture-tool", "tool_input": {"command": INPUT_SENTINEL}}),
        json!({"fixture_variable": VARIABLE_SENTINEL}),
    );
    logged_delivery(delivery, rules).await
}

/// One delivery under a captured subscriber, with the log text it wrote.
async fn logged_delivery(delivery: Delivery, rules: Vec<StoredRule>) -> (DriverOutcome, String) {
    let log = CapturedLog::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let outcome = delivery.deliver(rules).await;
    (outcome, log.text())
}

fn assert_names_rule_only(log: &str, rule: &str) {
    let lines: Vec<&str> = log.lines().filter(|line| line.contains(rule)).collect();
    assert!(!lines.is_empty(), "no log line names {rule}:\n{log}");
    for secret in [INPUT_SENTINEL, VARIABLE_SENTINEL] {
        assert!(!log.contains(secret), "the log carries {secret}:\n{log}");
    }
}

#[tokio::test]
async fn a_failed_condition_logs_its_rule_name_and_kind() {
    let (outcome, log) = logged(vec![rule(
        "fixture-failing-condition",
        "before_tool",
        "tool_input.get('command').fixture_no_such_method(fixture_variable)",
        REASON,
    )])
    .await;
    assert_eq!(
        outcome.response.decision,
        HookDecision::Block,
        "a failed condition on a block rule still fails closed"
    );
    assert_names_rule_only(&log, "fixture-failing-condition");
    assert!(
        log.lines()
            .any(|line| line.contains("fixture-failing-condition") && line.contains("kind=Subset")),
        "the line names the error kind:\n{log}"
    );
}

#[tokio::test]
async fn a_failed_template_logs_its_rule_name() {
    let (outcome, log) = logged(vec![rule(
        "fixture-failing-template",
        "before_tool",
        "True",
        "{{ tool_input.command.fixture_no_such_method(fixture_variable) }}",
    )])
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert_names_rule_only(&log, "fixture-failing-template");
    assert!(
        log.lines()
            .any(|line| line.contains("fixture-failing-template") && line.contains("kind=")),
        "the line names the error kind:\n{log}"
    );
}
