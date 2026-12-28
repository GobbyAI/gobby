//! RULE-1B parity: within a turn, a repeated identical block reason collapses to its rule header
//! (evaluation.py:141-152, applied at :400-406). Part A replays every recorded engine case whose
//! responses carry the collapse note. Part B replays the focused rows that Python's engine also
//! replays (tests/workflows/test_repeat_block_reason_rows.py). Each pass asserts its decision
//! and its reason byte for byte. Every mismatch is collected, and the test panics once.

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;

use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_workflows::definitions::{RuleDefinitionBody, StoredRule};
use gobby_workflows::engine::driver::RuleDriver;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

use driver_cases::{Admission, Probe};
use lifecycle_rewrite::{FixedProcess, Seams};

const COLLAPSE_NOTE: &str = "full reason shown earlier this turn";
const RECORDING: &str = include_str!("../../../tests/contracts/rules/cases/hardcoded.json");
const ROWS: &str = include_str!("fixtures/repeat_block_reason_rows.json");
/// The process token the Python recorder writes into every recorded case.
const RECORDER_PROCESS: &str = "synthetic-engine-process";

/// A recorded rule as a stored row. The recorder seeds the name on the row and validates only
/// its body; the default tag admits it through the unbound session's baseline selection.
fn stored(rule: &Value) -> StoredRule {
    let mut definition = rule.clone();
    let name = definition
        .as_object_mut()
        .expect("recorded rule object")
        .remove("name")
        .expect("recorded rule name");
    RuleDefinitionBody::parse(&definition).expect("valid recorded rule body");
    StoredRule {
        name: name.as_str().expect("recorded name string").into(),
        definition: Some(definition),
        tags: vec!["default".into()],
        source: "user".into(),
        ..driver_cases::note_row()
    }
}

/// One session's driver: the native driver with the native lifecycle over its own store.
fn session_driver(rules: &[Value], probe: Arc<Probe>) -> impl RuleDriver {
    let lifecycle = lifecycle_rewrite::subject(Seams {
        process: Arc::new(FixedProcess(RECORDER_PROCESS)),
        ..Seams::default()
    });
    driver_cases::subject(
        rules.iter().map(stored).collect(),
        probe,
        Arc::new(lifecycle),
    )
}

fn seeded_probe(variables: Option<&Value>) -> Arc<Probe> {
    let probe = Arc::new(Probe::default());
    if let Some(variables) = variables {
        *probe.persisted.lock().expect("fixture variables") =
            variables.as_object().cloned().expect("recorded variables");
    }
    probe
}

/// The expected decision and reason. An absent or empty response is allow with no reason.
fn expected(response: Option<&Value>) -> (String, Option<String>) {
    let decision = response
        .and_then(|response| response.get("decision"))
        .and_then(Value::as_str)
        .unwrap_or("allow");
    let reason = response
        .and_then(|response| response.get("reason"))
        .and_then(Value::as_str);
    (decision.to_owned(), reason.map(str::to_owned))
}

/// Runs one pass and returns its decision and reason, or a description of a pass that did not
/// complete.
async fn observed(
    driver: &impl RuleDriver,
    session: Uuid,
    spec: &Value,
) -> Result<(String, Option<String>), String> {
    let mut event = driver_cases::event(
        spec.get("source")
            .and_then(Value::as_str)
            .map_or(Some(SessionSource::Claude), SessionSource::from_wire)
            .expect("known event source"),
    );
    event.event_type = HookEventType::from_wire(spec["type"].as_str().expect("event type"))
        .expect("known event type");
    event.data = spec["data"].as_object().cloned().unwrap_or_default();
    event.metadata = spec
        .get("metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(Map::new);
    let outcome = driver
        .evaluate(driver_cases::input(
            &mut event,
            Some(session),
            &ToolClassPolicy::default(),
            &mut Admission::default(),
        ))
        .await
        .map_err(|error| format!("pass did not complete: {error:?}"))?;
    Ok((
        outcome.response.decision.as_str().to_owned(),
        outcome.response.reason,
    ))
}

fn compare(
    mismatches: &mut Vec<String>,
    at: String,
    want: (String, Option<String>),
    got: Result<(String, Option<String>), String>,
) {
    match got {
        Ok(got) if got == want => {}
        Ok(got) => mismatches.push(format!("{at}:\n  want {want:?}\n  got  {got:?}")),
        Err(error) => mismatches.push(format!("{at}:\n  want {want:?}\n  {error}")),
    }
}

fn report(mismatches: &[String], passes: usize) {
    assert!(
        mismatches.is_empty(),
        "{} of {passes} passes differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[tokio::test]
async fn recorded_engine_cases_collapse_a_repeated_block_reason() {
    let recording: Value = serde_json::from_str(RECORDING).expect("hardcoded recording");
    let cases: Vec<&Value> = recording["cases"]
        .as_array()
        .expect("recorded cases")
        .iter()
        .filter(|case| case["expect"].to_string().contains(COLLAPSE_NOTE))
        .collect();
    assert!(
        !cases.is_empty(),
        "no recorded case carries the collapse note"
    );
    let (mut mismatches, mut passes) = (Vec::new(), 0);
    for (index, case) in cases.into_iter().enumerate() {
        let id = case["id"].as_str().expect("case id");
        let session = Uuid::from_u128(0x5356_0000 + index as u128);
        let driver = session_driver(
            case["rules"].as_array().expect("recorded rules"),
            seeded_probe(case.get("variables")),
        );
        let sequence = case["sequence"].as_array().expect("recorded sequence");
        let events = std::iter::once(&case["event"]).chain(sequence);
        let recorded = case["expect"]["passes"]
            .as_array()
            .expect("recorded passes");
        // README: the passes are the event and then each sequence entry, in order.
        assert_eq!(
            recorded.len(),
            sequence.len() + 1,
            "{id}: one pass per event"
        );
        for (pass, (spec, expect)) in events.zip(recorded).enumerate() {
            passes += 1;
            // Replay the synthetic compact case at the native turn boundary. The
            // legacy recording models those final events as AfterAgent.
            let got =
                if id == "synthetic-hardcoded-compact-turn-auto" && spec["type"] == "after_agent" {
                    let mut native_spec = spec.clone();
                    native_spec["type"] = Value::String("stop".to_owned());
                    observed(&driver, session, &native_spec).await
                } else {
                    observed(&driver, session, spec).await
                };
            compare(
                &mut mismatches,
                format!("{id} pass {pass}"),
                expected(expect.get("response")),
                got,
            );
        }
    }
    report(&mismatches, passes);
}

#[tokio::test]
async fn focused_rows_collapse_a_repeated_block_reason() {
    let fixture: Value = serde_json::from_str(ROWS).expect("focused rows");
    let (mut mismatches, mut passes) = (Vec::new(), 0);
    for (index, row) in fixture["rows"]
        .as_array()
        .expect("fixture rows")
        .iter()
        .enumerate()
    {
        let id = row["id"].as_str().expect("row id");
        let rules = row["rules"].as_array().expect("row rules");
        // Each session has its own store, as each production session has its own variables.
        let mut sessions = BTreeMap::new();
        for (step, spec) in row["steps"]
            .as_array()
            .expect("row steps")
            .iter()
            .enumerate()
        {
            let label = spec["session"].as_str().expect("step session").to_owned();
            let next = sessions.len() as u128;
            let (session, driver) = sessions.entry(label).or_insert_with(|| {
                (
                    Uuid::from_u128(0x5356_1000 + index as u128 * 16 + next),
                    session_driver(rules, seeded_probe(None)),
                )
            });
            passes += 1;
            let got = observed(driver, *session, &spec["event"]).await;
            compare(
                &mut mismatches,
                format!("{id} step {step}"),
                expected(Some(&spec["expect"])),
                got,
            );
        }
    }
    assert!(passes > 0, "focused rows must exercise at least one step");
    report(&mismatches, passes);
}
