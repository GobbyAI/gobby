use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::Adapter;
use gobby_ingress::adapters::capabilities::provider_capabilities;
use gobby_ingress::adapters::codex::{
    CodexAdapter, CodexObservations, CommandExecutionResult, PendingShell,
};
use gobby_ingress::envelope::AdapterDelivery;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Map, Value, json};

use super::support::{event_expect_json, response_from_row, rows};

struct FixtureObservations(Option<&'static str>);

impl CodexObservations for FixtureObservations {
    fn observed_reasoning_effort(&self, data: &Map<String, Value>) -> Option<String> {
        assert!(!data.contains_key("transcript_path"));
        assert_eq!(
            data.get("canonical_code_navigation_segments"),
            Some(&json!([]))
        );
        self.0.map(str::to_owned)
    }

    fn pending_shell_call(
        &self,
        _data: &Map<String, Value>,
        _command: &str,
    ) -> Option<PendingShell> {
        None
    }

    fn command_execution_result(
        &self,
        _data: &Map<String, Value>,
    ) -> Option<CommandExecutionResult> {
        None
    }
}

fn delivery(hook_type: &str, input_data: Value) -> AdapterDelivery<'_> {
    AdapterDelivery {
        source: "codex",
        hook_type,
        key: None,
        platform_session_id: None,
        enqueued_at: None,
        input_data,
    }
}

#[test]
fn codex_reasoning_effort_uses_caller_observation() {
    let mut payload = rows("codex.json")
        .into_iter()
        .find(|row| row.id == "codex-in-SessionStart")
        .expect("recorded session start")
        .payload
        .expect("inbound payload");
    payload["effort"] = json!("unobserved");
    payload["transcript_path"] = json!("fixture-transcript");
    for effort in [Some("high"), None] {
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        let observations = FixtureObservations(effort);
        let adapter = CodexAdapter::new(
            "SessionStart",
            EpochScope::Local,
            &mut checkout,
            &observations,
        );
        let event = adapter
            .translate_to_hook_event(&delivery("SessionStart", payload.clone()))
            .expect("translated event")
            .expect("session start dispatched");
        assert_eq!(event.data.get("effort").and_then(Value::as_str), effort);
    }
}

#[test]
fn codex_cases_replay_equal() {
    let mut mismatches = Vec::new();
    let mut replayed = 0;
    for row in rows("codex.json") {
        let hook = row.hook_type.as_deref().expect("recorded Codex hook type");
        if matches!(hook, "PreModelRequest" | "PostModelRequest") {
            continue;
        }
        replayed += 1;
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        let adapter = CodexAdapter::new(
            hook,
            EpochScope::Local,
            &mut checkout,
            &FixtureObservations(None),
        );
        let actual = match row.kind.as_str() {
            "inbound" => adapter
                .translate_to_hook_event(&delivery(hook, row.payload.expect("inbound payload")))
                .map(|event| event.as_ref().map(event_expect_json)),
            "outbound" => adapter
                .translate_from_hook_response(response_from_row(&row.raw))
                .map(|output| Some(json!({"output": output}))),
            kind => panic!("unexpected Codex row kind {kind:?}"),
        };
        match actual {
            Ok(value) if value.as_ref() == Some(&row.expect) => {}
            Ok(value) => mismatches.push(format!(
                "{}: expected {}, got {value:?}",
                row.id, row.expect
            )),
            Err(error) => mismatches.push(format!("{}: {error}", row.id)),
        }
    }
    assert_eq!(replayed, 26);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn codex_retired_model_request_hooks_are_absent() {
    let capabilities = provider_capabilities("codex").expect("Codex capabilities");
    let mut retired = Vec::new();
    for row in rows("codex.json") {
        let hook = row.hook_type.as_deref().expect("recorded Codex hook type");
        if !matches!(hook, "PreModelRequest" | "PostModelRequest") {
            continue;
        }
        retired.push(row.id);
        assert!(capabilities.get_hook(hook).is_none());
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        let adapter = CodexAdapter::new(
            hook,
            EpochScope::Local,
            &mut checkout,
            &FixtureObservations(None),
        );
        let output = adapter
            .handle_native(
                &delivery(hook, row.payload.unwrap_or_else(|| json!({}))),
                |_| panic!("retired model request dispatched"),
            )
            .expect("retired delivery ignored");
        assert!(output.is_empty());
    }
    assert_eq!(
        retired,
        [
            "codex-in-PreModelRequest",
            "codex-in-PostModelRequest",
            "codex-out-PreModelRequest",
            "codex-out-PostModelRequest",
        ]
    );
}
