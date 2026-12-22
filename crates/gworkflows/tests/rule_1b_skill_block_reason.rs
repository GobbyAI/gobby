//! RULE-1B parity: a BeforeTool block whose reason carries a shared skill fetch directive gains
//! the atomicity notice once (`format_skill_block_reason`, formatting.py:37-56, applied last in
//! `_finalize_block_response`, evaluation.py:409-412, after the verbose-once collapse). The
//! focused rows are the ones Python's engine also replays
//! (tests/workflows/test_skill_block_reason_rows.py): each step asserts its decision, its reason
//! byte for byte and the block state it records. The exits drive the proxy block and the
//! enforcement refusal through the lifecycle's seams. Every mismatch is collected, and each test
//! panics once.

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_workflows::definitions::{RuleDefinitionBody, StoredRule};
use gobby_workflows::engine::driver::{DriverError, RuleDriver};
use gobby_workflows::engine::pass::CheckoutHelpers;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use driver_cases::{Admission, Probe};
use lifecycle_rewrite::{
    DenialRecord, EnforcementDenial, EnforcementInput, FixedProcess, ProxyResult, ScriptedPasses,
    ScriptedProxy, Seams, StepVerdict, ToolEnforcement, pass, proxy_hook, run_event, subject,
};

const ROWS: &str = include_str!("fixtures/skill_block_reason_rows.json");
const PROCESS: &str = "synthetic-engine-process";

fn fixture() -> Value {
    serde_json::from_str(ROWS).expect("skill block reason rows")
}

/// A fixture rule as a stored row, admitted by the default tag.
fn stored(rule: &Value) -> StoredRule {
    let mut definition = rule.clone();
    let name = definition
        .as_object_mut()
        .expect("fixture rule object")
        .remove("name")
        .expect("fixture rule name");
    RuleDefinitionBody::parse(&definition).expect("valid fixture rule body");
    StoredRule {
        name: name.as_str().expect("fixture name string").into(),
        definition: Some(definition),
        tags: vec!["default".into()],
        source: "user".into(),
        ..driver_cases::note_row()
    }
}

/// The step's expected decision, reason and recorded variables.
fn expected(expect: &Value) -> Value {
    json!({
        "decision": expect["decision"],
        "reason": expect.get("reason").cloned().unwrap_or(Value::Null),
        "variables": expect.get("variables").cloned().unwrap_or_else(|| json!({})),
    })
}

#[tokio::test]
async fn focused_rows_add_the_skill_block_notice() {
    let fixture = fixture();
    let (mut mismatches, mut checks) = (Vec::new(), 0);
    for (index, row) in fixture["rows"]
        .as_array()
        .expect("fixture rows")
        .iter()
        .enumerate()
    {
        let id = row["id"].as_str().expect("row id");
        let rules = row["rules"].as_array().expect("row rules");
        let probe = Arc::new(Probe::default());
        let lifecycle = subject(Seams {
            process: Arc::new(FixedProcess(PROCESS)),
            ..Seams::default()
        });
        let driver = driver_cases::subject(
            rules.iter().map(stored).collect(),
            probe.clone(),
            Arc::new(lifecycle),
        );
        let session = Uuid::from_u128(0x5358_0000 + index as u128);
        for (step, spec) in row["steps"]
            .as_array()
            .expect("row steps")
            .iter()
            .enumerate()
        {
            checks += 1;
            let event_spec = &spec["event"];
            let mut event = driver_cases::event(SessionSource::Claude);
            event.event_type =
                HookEventType::from_wire(event_spec["type"].as_str().expect("event type"))
                    .expect("known event type");
            event.data = event_spec["data"].as_object().cloned().unwrap_or_default();
            let want = expected(&spec["expect"]);
            let outcome = driver
                .evaluate(driver_cases::input(
                    &mut event,
                    Some(session),
                    &ToolClassPolicy::default(),
                    &mut Admission::default(),
                ))
                .await;
            let got = match outcome {
                Ok(outcome) => {
                    let persisted = probe.variables();
                    let recorded: Map<String, Value> = want["variables"]
                        .as_object()
                        .expect("expected variables")
                        .keys()
                        .map(|key| {
                            (
                                key.clone(),
                                persisted.get(key).cloned().unwrap_or(Value::Null),
                            )
                        })
                        .collect();
                    json!({
                        "decision": outcome.response.decision.as_str(),
                        "reason": outcome.response.reason,
                        "variables": recorded,
                    })
                }
                Err(error) => json!({"error": format!("{error:?}")}),
            };
            if got != want {
                mismatches.push(format!("{id} step {step}:\n  want {want}\n  got  {got}"));
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {checks} checks differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// Declines every tool with the fixture's reason, as a step refusal does.
struct ScriptedRefusal(String);

impl ToolEnforcement for ScriptedRefusal {
    fn agent<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>> {
        Box::pin(async move {
            Ok(Some(EnforcementDenial {
                rule_name: "fixture-enforcement",
                reason: self.0.clone(),
                record: DenialRecord::default(),
            }))
        })
    }

    fn step<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        Box::pin(async { Ok(StepVerdict::default()) })
    }
}

#[tokio::test]
async fn proxy_and_refusal_exits_add_the_skill_block_notice() {
    let fixture = fixture();
    let (mut mismatches, mut checks) = (Vec::new(), 0);
    for case in fixture["exits"].as_array().expect("fixture exits") {
        checks += 1;
        let id = case["id"].as_str().expect("exit id");
        let input = case["input"].as_str().expect("exit input");
        let (seams, passes) = match case["exit"].as_str().expect("exit kind") {
            "proxy" => {
                let denial = HookResponse {
                    decision: HookDecision::Block,
                    reason: Some(input.to_owned()),
                    ..Default::default()
                };
                (
                    Seams {
                        proxies: Arc::new(ScriptedProxy::new(ProxyResult::Block(Box::new(denial)))),
                        ..Seams::default()
                    },
                    vec![pass(None, vec![proxy_hook()], Vec::new())],
                )
            }
            "refuse" => (
                Seams {
                    enforcement: Arc::new(ScriptedRefusal(input.to_owned())),
                    ..Seams::default()
                },
                Vec::new(),
            ),
            other => panic!("{id}: unknown exit {other}"),
        };
        let lifecycle = subject(seams);
        let mut passes = ScriptedPasses::new(passes);
        let outcome = run_event(
            &lifecycle,
            HookEventType::BeforeTool,
            json!({"tool_name": "Bash", "tool_input": {"command": "echo a"}}),
            &Map::new(),
            false,
            &mut passes,
        )
        .await
        .expect("completed fixture event");
        let want = (
            HookDecision::Block,
            case["expect"].as_str().map(str::to_owned),
        );
        let got = (outcome.response.decision, outcome.response.reason);
        if got != want {
            mismatches.push(format!("{id}:\n  want {want:?}\n  got  {got:?}"));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {checks} checks differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}
