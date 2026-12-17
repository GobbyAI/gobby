//! The block-side producer of the blocked-tool recovery state (evaluation.py:384-395;
//! blocked_tool_recovery.py:193-205). An original BeforeTool block records the tool identity,
//! the resolved rule name, the final reason and the gates' recovery conditions on the block
//! scope. Turn-end, Stop and every other event's blocks record nothing.

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;

use std::sync::Arc;

use gobby_workflows::engine::driver::DriverOutcome;
use gobby_workflows::engine::pass::{BlockGate, PassOutcome};
use gobby_workflows::event::{HookDecision, HookEventType, HookResponse};
use lifecycle_rewrite::{
    ENFORCEMENT_REASON, ProxyResult, RecordingEnforcement, ScriptedPasses, ScriptedProxy, Seams,
    gate, object, pass, proxy_hook, replay, run_event, subject,
};
use serde_json::{Map, Value, json};

const FIX: &str = "event['tool_input']['command'] == 'fixture-fix'";

fn bash(command: &str) -> Value {
    json!({"tool_name": "Bash", "tool_input": {"command": command}})
}

fn recovering(name: &str, reason: &str, recovery_when: Option<&str>) -> BlockGate {
    BlockGate {
        recovery_when: recovery_when.map(str::to_owned),
        ..gate(name, reason)
    }
}

async fn run(
    seams: Seams,
    kind: HookEventType,
    data: Value,
    variables: &Map<String, Value>,
    results: Vec<PassOutcome>,
) -> (DriverOutcome, ScriptedPasses) {
    let lifecycle = subject(seams);
    let mut passes = ScriptedPasses::new(results);
    let outcome = run_event(&lifecycle, kind, data, variables, false, &mut passes)
        .await
        .expect("completed fixture event");
    (outcome, passes)
}

/// The four recorded keys as one value, read from `scope`.
fn recorded(scope: &Map<String, Value>) -> Value {
    json!({
        "tool": scope.get("_last_blocked_tool"),
        "rule": scope.get("_last_blocked_rule_name"),
        "reason": scope.get("_last_blocked_reason"),
        "conditions": scope.get("_last_blocked_recovery_conditions"),
    })
}

fn expected(tool: &str, rule: &str, reason: &str, conditions: Value) -> Value {
    json!({"tool": tool, "rule": rule, "reason": reason, "conditions": conditions})
}

/// No original block is recorded: each key is absent or cleared, and no agent scope is written.
fn assert_unrecorded(changes: &Map<String, Value>, case: &str) {
    for key in [
        "_last_blocked_tool",
        "_last_blocked_rule_name",
        "_last_blocked_reason",
    ] {
        let value = changes.get(key).and_then(Value::as_str).unwrap_or_default();
        assert_eq!(value, "", "{case}: {key}");
    }
    let conditions = changes.get("_last_blocked_recovery_conditions");
    assert!(
        conditions.is_none() || conditions == Some(&json!([])),
        "{case}: _last_blocked_recovery_conditions"
    );
    assert!(
        !changes.contains_key("_last_blocked_scopes"),
        "{case}: no agent scope"
    );
}

fn gated(gates: Vec<BlockGate>) -> Vec<PassOutcome> {
    vec![pass(None, Vec::new(), gates)]
}

fn fixture_gate() -> BlockGate {
    recovering("fixture-gate", "fixture stop", Some(FIX))
}

#[tokio::test]
async fn a_single_gate_block_records_its_name_reason_and_condition() {
    let (outcome, _) = run(
        Seams::default(),
        HookEventType::BeforeTool,
        bash("fixture"),
        &Map::new(),
        gated(vec![fixture_gate()]),
    )
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Block);
    let reason = outcome.response.reason.clone().expect("block reason");
    assert_eq!(
        reason,
        "Rule enforced by Gobby: [fixture-gate]\nfixture stop"
    );
    assert_eq!(
        recorded(&outcome.eager_changes),
        expected("Bash", "fixture-gate", &reason, json!([FIX]))
    );
}

#[tokio::test]
async fn an_aggregated_block_records_the_header_name_and_every_truthy_condition() {
    let gates = vec![
        recovering("fixture-first", "first stop", Some(FIX)),
        recovering("fixture-second", "second stop", None),
        recovering("fixture-third", "third stop", Some("")),
        recovering(
            "fixture-fourth",
            "fourth stop",
            Some("variables['fixture_ready']"),
        ),
    ];
    let (outcome, _) = run(
        Seams::default(),
        HookEventType::BeforeTool,
        json!({"tool_name": "mcp__fixture-server__fixture_tool", "tool_input": {}}),
        &Map::new(),
        gated(gates),
    )
    .await;
    let reason = outcome.response.reason.clone().expect("block reason");
    assert!(
        reason.starts_with("Rule enforced by Gobby: [aggregated:4-gates]\n"),
        "{reason}"
    );
    assert_eq!(
        recorded(&outcome.eager_changes),
        expected(
            "fixture-server:fixture_tool",
            "aggregated:4-gates",
            &reason,
            json!([FIX, "variables['fixture_ready']"]),
        )
    );
}

#[tokio::test]
async fn an_enforcement_refusal_records_its_rule_with_no_conditions() {
    let (outcome, passes) = run(
        Seams {
            enforcement: Arc::new(RecordingEnforcement::default()),
            ..Seams::default()
        },
        HookEventType::BeforeTool,
        json!({"tool_name": "Edit", "tool_input": {"file_path": "/fixture/a.txt"}}),
        &Map::new(),
        Vec::new(),
    )
    .await;
    assert!(passes.calls.is_empty(), "the refusal ends the event");
    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert_eq!(
        recorded(&outcome.eager_changes),
        expected("Edit", "fixture-enforcement", ENFORCEMENT_REASON, json!([]))
    );
}

#[tokio::test]
async fn a_proxy_block_records_the_proxy_stage() {
    let denial = HookResponse {
        decision: HookDecision::Block,
        reason: Some("fixture proxy stop".into()),
        ..Default::default()
    };
    let (outcome, _) = run(
        Seams {
            proxies: Arc::new(ScriptedProxy::new(ProxyResult::Block(Box::new(denial)))),
            ..Seams::default()
        },
        HookEventType::BeforeTool,
        bash("fixture"),
        &Map::new(),
        vec![pass(None, vec![proxy_hook()], Vec::new())],
    )
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert_eq!(
        recorded(&outcome.eager_changes),
        expected("Bash", "rtk-pipeline", "fixture proxy stop", json!([]))
    );
}

#[tokio::test]
async fn an_agent_block_records_into_its_own_scope_only() {
    let mut data = bash("fixture");
    data["agent_id"] = json!("fixture-agent");
    let variables = object(json!({"_last_blocked_tool": "Read", "fixture_flat": "kept"}));
    let (outcome, _) = run(
        Seams::default(),
        HookEventType::BeforeTool,
        data,
        &variables,
        gated(vec![fixture_gate()]),
    )
    .await;
    let reason = outcome.response.reason.clone().expect("block reason");
    let scope = outcome.eager_changes["_last_blocked_scopes"]["fixture-agent"]
        .as_object()
        .expect("agent block scope");
    assert_eq!(
        recorded(scope),
        expected("Bash", "fixture-gate", &reason, json!([FIX]))
    );
    for key in [
        "_last_blocked_tool",
        "_last_blocked_rule_name",
        "_last_blocked_reason",
        "_last_blocked_recovery_conditions",
        "fixture_flat",
    ] {
        assert!(
            !outcome.eager_changes.contains_key(key),
            "flat {key} untouched"
        );
    }
}

/// Block, then repeat: the stored condition decides whether the repeat is charged.
#[tokio::test]
async fn a_recorded_block_drives_remediation_and_retry_charging() {
    let (blocked, _) = run(
        Seams::default(),
        HookEventType::BeforeTool,
        bash("fixture"),
        &Map::new(),
        gated(vec![fixture_gate()]),
    )
    .await;
    let after_block = blocked.eager_changes;

    let (_, passes) = run(
        Seams::default(),
        HookEventType::BeforeTool,
        bash("fixture-fix"),
        &after_block,
        gated(vec![fixture_gate()]),
    )
    .await;
    let seen = &passes.variables[0];
    assert_eq!(seen.get("consecutive_tool_blocks"), Some(&json!(0)));
    assert_eq!(seen.get("_last_blocked_tool"), Some(&json!("")));

    let (_, passes) = run(
        Seams::default(),
        HookEventType::BeforeTool,
        bash("fixture"),
        &after_block,
        gated(vec![fixture_gate()]),
    )
    .await;
    let seen = &passes.variables[0];
    assert_eq!(seen.get("consecutive_tool_blocks"), Some(&json!(1)));
    assert_eq!(seen.get("_last_blocked_tool"), Some(&json!("Bash")));
}

#[tokio::test]
async fn an_allowed_tool_records_nothing() {
    let (outcome, _) = run(
        Seams::default(),
        HookEventType::BeforeTool,
        bash("fixture"),
        &Map::new(),
        gated(Vec::new()),
    )
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    assert_unrecorded(&outcome.eager_changes, "allow");
}

#[tokio::test]
async fn blocks_outside_before_tool_record_nothing() {
    let cases = [
        (
            "stop gate",
            HookEventType::Stop,
            json!({}),
            gated(vec![fixture_gate()]),
        ),
        (
            "stop override",
            HookEventType::Stop,
            json!({"tool_block_pending": true}),
            gated(Vec::new()),
        ),
        (
            "after tool gate",
            HookEventType::AfterTool,
            json!({}),
            gated(vec![fixture_gate()]),
        ),
        (
            "before agent gate",
            HookEventType::BeforeAgent,
            json!({}),
            gated(vec![fixture_gate()]),
        ),
    ];
    for (case, kind, variables, results) in cases {
        let (outcome, _) = run(
            Seams::default(),
            kind,
            bash("fixture"),
            &object(variables),
            results,
        )
        .await;
        assert_eq!(outcome.response.decision, HookDecision::Block, "{case}");
        assert_unrecorded(&outcome.eager_changes, case);
    }
}

fn retry_gate() -> BlockGate {
    BlockGate {
        retry_limit: true,
        ..recovering("fixture-retry", "fixture retry stop", Some("True"))
    }
}

/// The retry-limit escalation is not an original block (evaluation.py:385): a gate list holding
/// a retry-limit gate, alone or beside an ordinary one, keeps the recorded block. An ordinary
/// list over the same prior block replaces it. True retry-limit preemption is still owed.
#[tokio::test]
async fn a_retry_limit_gate_keeps_the_recorded_block() {
    let prior = object(json!({
        "_last_blocked_tool": "Bash",
        "_last_blocked_rule_name": "fixture-prior",
        "_last_blocked_reason": "fixture prior reason",
        "_last_blocked_recovery_conditions": ["variables['fixture_never']"],
    }));
    let kept = expected(
        "Bash",
        "fixture-prior",
        "fixture prior reason",
        json!(["variables['fixture_never']"]),
    );
    let cases = [
        ("retry-limit only", vec![retry_gate()], true),
        ("mixed", vec![fixture_gate(), retry_gate()], true),
        ("ordinary", vec![fixture_gate()], false),
    ];
    for (case, gates, keeps) in cases {
        let (outcome, _) = run(
            Seams::default(),
            HookEventType::BeforeTool,
            bash("fixture"),
            &prior,
            gated(gates),
        )
        .await;
        assert_eq!(outcome.response.decision, HookDecision::Block, "{case}");
        let mut after = prior.clone();
        after.extend(outcome.eager_changes);
        let want = if keeps {
            kept.clone()
        } else {
            let reason = outcome.response.reason.clone().expect("block reason");
            expected("Bash", "fixture-gate", &reason, json!([FIX]))
        };
        assert_eq!(recorded(&after), want, "{case}");
        assert_eq!(
            after.get("consecutive_tool_blocks"),
            Some(&json!(1)),
            "{case}"
        );
    }
}

/// `ensure_block_reason` for the proxy-hook block (core.py:722-729,
/// blocked_tool_recovery.py:146-170): the stage's exact fallback.
const PROXY_FALLBACK: &str = "Rule enforced by Gobby: [rtk-pipeline]\nGobby blocked this event without providing a reason. This is a bug.";

/// A proxy-hook block whose response carries `reason`.
async fn proxy_block(reason: Option<&str>) -> DriverOutcome {
    let denial = HookResponse {
        decision: HookDecision::Block,
        reason: reason.map(str::to_owned),
        ..Default::default()
    };
    let (outcome, _) = run(
        Seams {
            proxies: Arc::new(ScriptedProxy::new(ProxyResult::Block(Box::new(denial)))),
            ..Seams::default()
        },
        HookEventType::BeforeTool,
        bash("fixture"),
        &Map::new(),
        vec![pass(None, vec![proxy_hook()], Vec::new())],
    )
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Block);
    outcome
}

#[tokio::test]
async fn a_reasonless_proxy_block_shows_and_records_the_stage_fallback() {
    for reason in [None, Some(""), Some(" \n\t "), Some("\u{1f}\u{a0}")] {
        let outcome = proxy_block(reason).await;
        assert_eq!(
            outcome.response.reason.as_deref(),
            Some(PROXY_FALLBACK),
            "{reason:?}"
        );
        assert_eq!(
            recorded(&outcome.eager_changes),
            expected("Bash", "rtk-pipeline", PROXY_FALLBACK, json!([])),
            "{reason:?}"
        );
    }
}

/// Python's `str.strip` also strips the separator controls U+001C..U+001F.
#[tokio::test]
async fn a_proxy_reason_is_stripped_where_it_shows_and_where_it_is_recorded() {
    for reason in [
        "  fixture proxy stop \n",
        "\u{1c}fixture proxy stop\u{1f}\u{2003}",
    ] {
        let outcome = proxy_block(Some(reason)).await;
        assert_eq!(
            outcome.response.reason.as_deref(),
            Some("fixture proxy stop"),
            "{reason:?}"
        );
        assert_eq!(
            recorded(&outcome.eager_changes),
            expected("Bash", "rtk-pipeline", "fixture proxy stop", json!([])),
            "{reason:?}"
        );
    }
}

/// The first pass's input rewrite.
fn fixture_rewrite() -> Map<String, Value> {
    object(json!({"command": "fixture-rewritten"}))
}

/// `pass` whose response also carries the rewrite effect's approval.
fn approving(
    modified_input: Option<Map<String, Value>>,
    proxy: bool,
    gates: Vec<BlockGate>,
) -> PassOutcome {
    let hooks = if proxy {
        vec![proxy_hook()]
    } else {
        Vec::new()
    };
    let mut outcome = pass(modified_input, hooks, gates);
    outcome.response.auto_approve = true;
    outcome
}

fn proxied() -> Arc<ScriptedProxy> {
    Arc::new(ScriptedProxy::new(ProxyResult::Changed(object(
        json!({"command": "fixture-proxied"}),
    ))))
}

/// A blocked call never carries an input rewrite or an approval (evaluation.py:308-314): a gate
/// block, a turn-end override block, a block from the replay after the rewrite or the proxy
/// change, and a proxy hook's own block all drop both.
#[tokio::test]
async fn a_block_carries_no_rewrite_or_approval() {
    let cases = [
        (
            "gate block",
            Seams::default(),
            HookEventType::BeforeTool,
            Map::new(),
            vec![approving(
                Some(fixture_rewrite()),
                false,
                vec![fixture_gate()],
            )],
        ),
        (
            "stop override",
            Seams::default(),
            HookEventType::Stop,
            object(json!({"tool_block_pending": true})),
            vec![approving(Some(fixture_rewrite()), false, Vec::new())],
        ),
        (
            "replay after the rewrite",
            Seams::default(),
            HookEventType::BeforeTool,
            Map::new(),
            vec![
                approving(Some(fixture_rewrite()), true, Vec::new()),
                replay(vec![fixture_gate()]),
            ],
        ),
        (
            "replay after the proxy change",
            Seams {
                proxies: proxied(),
                ..Seams::default()
            },
            HookEventType::BeforeTool,
            Map::new(),
            vec![
                approving(None, true, Vec::new()),
                replay(vec![fixture_gate()]),
            ],
        ),
        (
            "proxy block",
            Seams {
                proxies: Arc::new(ScriptedProxy::new(ProxyResult::Block(Box::new(
                    HookResponse {
                        decision: HookDecision::Block,
                        reason: Some("fixture proxy stop".into()),
                        modified_input: Some(object(json!({"command": "fixture-misleading"}))),
                        auto_approve: true,
                        ..Default::default()
                    },
                )))),
                ..Seams::default()
            },
            HookEventType::BeforeTool,
            Map::new(),
            vec![pass(None, vec![proxy_hook()], Vec::new())],
        ),
    ];
    for (case, seams, kind, variables, results) in cases {
        let (outcome, _) = run(seams, kind, bash("fixture"), &variables, results).await;
        assert_eq!(outcome.response.decision, HookDecision::Block, "{case}");
        assert_eq!(outcome.response.modified_input, None, "{case}");
        assert!(!outcome.response.auto_approve, "{case}");
    }
}

/// An allowed call keeps the rewrite and the approval, before and after the proxy change.
#[tokio::test]
async fn an_allowed_rewrite_keeps_its_input_and_approval() {
    let (outcome, _) = run(
        Seams::default(),
        HookEventType::BeforeTool,
        bash("fixture"),
        &Map::new(),
        vec![approving(Some(fixture_rewrite()), false, Vec::new())],
    )
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    assert_eq!(outcome.response.modified_input, Some(fixture_rewrite()));
    assert!(outcome.response.auto_approve);

    let (outcome, _) = run(
        Seams {
            proxies: proxied(),
            ..Seams::default()
        },
        HookEventType::BeforeTool,
        bash("fixture"),
        &Map::new(),
        vec![approving(None, true, Vec::new()), replay(Vec::new())],
    )
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    let command = outcome
        .response
        .modified_input
        .as_ref()
        .and_then(|input| input.get("command"));
    assert_eq!(command, Some(&json!("fixture-proxied")));
    assert!(outcome.response.auto_approve);
}
