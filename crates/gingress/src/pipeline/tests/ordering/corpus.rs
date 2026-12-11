use super::*;
use crate::{
    adapters::{Adapter, claude::ClaudeAdapter},
    envelope::AdapterDelivery,
};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout, memory::ScriptedCheckout};
use serde_json::Value;

fn row(id: &str) -> Value {
    let rows: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/edge.json"
    )))
    .unwrap();
    rows["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .expect("P0 recorded case")
        .clone()
}

fn run_recorded(row: &Value, script: &Script) {
    let hook = row["hook_type"].as_str().unwrap();
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut checkout = CheckoutReads::new(
        EpochScope::Local,
        "/synthetic/project",
        &local,
        &mut backend,
    );
    let adapter = ClaudeAdapter::new(hook, EpochScope::Local, &mut checkout);
    // The recorded startup and prompt precede this delivery. The scripted
    // preparation port stands in for that established session; full setup
    // replay and its durable effects remain activation proof debts.
    let setup = row["setup"].as_array().expect("P0 setup deliveries");
    assert_eq!(setup.len(), 2);
    assert_eq!(setup[0]["hook_type"], "session-start");
    assert_eq!(setup[1]["hook_type"], "user-prompt-submit");
    let mut delivery = adapter
        .translate_to_hook_event(&AdapterDelivery {
            source: "claude",
            hook_type: hook,
            key: None,
            platform_session_id: None,
            enqueued_at: None,
            input_data: row["payload"].clone(),
        })
        .expect("P0 adapter translation")
        .expect("P0 normalized event");
    assert_eq!(
        delivery.event_type.as_str(),
        row["expect"]["event_type"].as_str().unwrap()
    );
    let response = dispatch(script, &mut delivery);
    // Only the observed decision/reason and real native output are credited.
    // The P0 collaborator trace is observation-only and is never a script of return values.
    assert_eq!(
        response.as_ref().map(|response| {
            json!({"decision":response.decision.as_str(), "reason":response.reason})
        }),
        Ok(row["expect"]["response"].clone())
    );
    let native = adapter
        .translate_from_hook_response(response.expect("recorded manager response"))
        .expect("P0 native translation");
    assert_eq!(json!(native), row["expect"]["native_output"]);
    script.finished();
}

#[test]
fn pipeline_order_replays_equal_rule_block_decision() {
    use Action::*;
    let row = row("claude-rule-block-short-circuits-handler");
    let rule = &row["rules"][0];
    let effect = &rule["effects"][0];
    assert_eq!(effect["type"], "block");
    assert_eq!(rule["event"], "before_tool");
    let command = row["payload"]["tool_input"]["command"].as_str().unwrap();
    assert!(
        regex::Regex::new(effect["command_pattern"].as_str().unwrap())
            .unwrap()
            .is_match(command)
    );
    assert!(
        effect["tools"]
            .as_array()
            .unwrap()
            .contains(&row["payload"]["tool_name"])
    );
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    script.recorded_rule = Some((
        row["payload"]["tool_name"].as_str().unwrap().into(),
        effect["command_pattern"].as_str().unwrap().into(),
    ));
    script.rule_response = HookResponse {
        decision: HookDecision::Block,
        reason: Some(format!(
            "Rule enforced by Gobby: [{}]\n{}",
            rule["name"].as_str().unwrap(),
            effect["reason"].as_str().unwrap()
        )),
        ..Default::default()
    };
    run_recorded(&row, &script);
}

#[test]
fn pipeline_order_replays_equal_blocking_webhook_decision() {
    use Action::*;
    let row = row("claude-blocking-webhook-denies-tool");
    assert_eq!(row["webhook"]["endpoint"]["can_block"], true);
    assert_eq!(row["webhook"]["reply"]["status"], 200);
    let reply = &row["webhook"]["reply"]["json"];
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
        BlockingWebhook,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    script.webhook_response = Some(HookResponse {
        decision: HookDecision::from_wire(reply["decision"].as_str().unwrap()).unwrap(),
        reason: Some(reply["reason"].as_str().unwrap().into()),
        ..Default::default()
    });
    run_recorded(&row, &script);
}
