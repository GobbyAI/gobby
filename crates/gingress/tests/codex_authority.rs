//! Codex adapter authority and boundary cases recorded from live Python
//! (`tests/fixtures/codex_authority/record_cases.py`): shell cwd proof by delivery scope, and
//! the unproven-cwd metadata a missing proof leaves. Failure output names case ids only.

use std::cell::Cell;

use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::Adapter;
use gobby_ingress::adapters::codex::{
    CodexAdapter, CodexObservations, CommandExecutionResult, PendingShell,
};
use gobby_ingress::envelope::AdapterDelivery;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Map, Value};

#[allow(dead_code)]
#[path = "adapters_corpus/support.rs"]
mod support;

use support::event_expect_json;

const HUB: &str = "7a1e2b3c-4d5e-4f60-8172-839405162738";
const NODE: &str = "0f1e2d3c-4b5a-4968-8776-655443322110";
/// The recorder's placeholder for the case's rollout path.
const TRANSCRIPT: &str = "<transcript>";
/// Any absolute path: the recorded event scrubs it to `<path>`.
const ROLLOUT: &str = "/srv/codex/sessions/rollout.jsonl";

/// Observations that hold no evidence, counting the transcript lookups the adapter asks for.
#[derive(Default)]
struct NoEvidence {
    transcript_lookups: Cell<usize>,
}

impl CodexObservations for NoEvidence {
    fn observed_reasoning_effort(&self, _data: &Map<String, Value>) -> Option<String> {
        None
    }

    fn pending_shell_call(
        &self,
        _data: &Map<String, Value>,
        _command: &str,
    ) -> Option<PendingShell> {
        self.transcript_lookups
            .set(self.transcript_lookups.get() + 1);
        None
    }

    fn command_execution_result(
        &self,
        _data: &Map<String, Value>,
    ) -> Option<CommandExecutionResult> {
        self.transcript_lookups
            .set(self.transcript_lookups.get() + 1);
        None
    }
}

fn cases(file: &str) -> Vec<Value> {
    let text = match file {
        "no_transcript.json" => include_str!("fixtures/codex_authority/no_transcript.json"),
        other => panic!("unknown case file {other}"),
    };
    let mut document: Value = serde_json::from_str(text).expect("recorded case file is JSON");
    std::mem::take(document["cases"].as_array_mut().expect("cases array"))
}

fn scope(case: &Value) -> EpochScope {
    match case["scope"].as_str() {
        Some("local") => EpochScope::Local,
        Some("node") => {
            EpochScope::admit(Some(NODE), Some(NODE), Ok(HUB)).expect("admit fixture node")
        }
        other => panic!("unknown scope {other:?}"),
    }
}

fn payload(case: &Value) -> Value {
    let mut payload = case["payload"].clone();
    if payload["transcript_path"] == TRANSCRIPT {
        payload["transcript_path"] = Value::from(ROLLOUT);
    }
    payload
}

#[test]
fn codex_shell_cwd_proof_without_transcript_matches_python() {
    let cases = cases("no_transcript.json");
    assert_eq!(cases.len(), 6, "recorded no-transcript cases");
    let mut mismatches = Vec::new();
    for case in cases {
        let id = case["id"].as_str().expect("case id");
        let hook = case["hook_type"].as_str().expect("case hook type");
        let scope = scope(&case);
        let observations = NoEvidence::default();
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(scope, "/srv/app", &local, &mut backend);
        let delivery = AdapterDelivery {
            source: "codex",
            hook_type: hook,
            key: None,
            platform_session_id: None,
            enqueued_at: None,
            input_data: payload(&case),
        };
        match CodexAdapter::new(hook, scope, &mut checkout, &observations)
            .translate_to_hook_event(&delivery)
        {
            Ok(event)
                if event.as_ref().map(event_expect_json).as_ref() == Some(&case["expect"]) => {}
            Ok(_) => mismatches.push(format!("{id}: event")),
            Err(_) => mismatches.push(format!("{id}: translation error")),
        }
        if matches!(scope, EpochScope::Remote(_)) && observations.transcript_lookups.get() != 0 {
            mismatches.push(format!(
                "{id}: node delivery consulted hub transcript evidence"
            ));
        }
        if !backend.is_complete() {
            mismatches.push(format!("{id}: unexpected node checkout reads"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
