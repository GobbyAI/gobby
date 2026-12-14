use std::sync::Arc;

use super::*;
use crate::{
    adapters::{Adapter, claude::ClaudeAdapter},
    envelope::AdapterDelivery,
};
use gobby_workflows::{
    definitions::{DefinitionsUnavailable, RuleDefinitionBody, RuleTriggerEvent, StoredRule},
    engine::{
        RuleHelpers,
        compiled::{CompiledRuleSource, CompiledRules, RevisionVector, rule_functions},
        pass::{PassDriver, PassInput},
    },
    seams::{CheckoutReads, LocalCheckout, memory::ScriptedCheckout},
    templates::Templates,
};
use serde_json::Value;
use uuid::Uuid;

pub(super) struct RecordedRule(StoredRule);

impl CompiledRuleSource for RecordedRule {
    async fn revisions(&self) -> Result<RevisionVector, DefinitionsUnavailable> {
        Ok(RevisionVector {
            rules: 1,
            agents: 1,
            step_workflows: 1,
        })
    }

    async fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> Result<Vec<StoredRule>, DefinitionsUnavailable> {
        assert!(triggers.contains(&RuleTriggerEvent::BeforeTool));
        assert_eq!(project_id, None);
        Ok(vec![self.0.clone()])
    }
}

impl RecordedRule {
    pub(super) async fn evaluate(&self, input: DriverInput<'_>) -> DriverOutcome {
        assert_eq!(input.event.event_type, HookEventType::BeforeTool);
        let driver = PassDriver::new(CompiledRules::new(
            Arc::new(rule_functions),
            Arc::new(Templates::new()),
        ));
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(input.checkout_origin, "", &local, &mut backend);
        let pass = PassInput {
            triggers: &[RuleTriggerEvent::BeforeTool],
            event_type: "before_tool",
            project_id: None,
            project_path: None,
            data: &input.event.data,
            metadata: &input.event.metadata,
            variables: &Default::default(),
            is_spawned_agent: false,
            agent: None,
            tool_classes: input.tool_classes,
            host: &RuleHelpers::new(),
            path_host: None,
            can_rewrite_input: true,
        };
        let result = driver
            .evaluate(self, &pass, &mut reads, None, None)
            .await
            .expect("recorded rule pass");
        assert_eq!(result.matched, [self.0.id]);
        assert!(result.proxy_hooks.is_empty());
        DriverOutcome {
            response: result.response,
            eager_changes: result.eager_changes,
            staged_effects: Default::default(),
            outcome: result.outcome,
            audit_records: vec![],
            observed_claim_task_id: None,
        }
    }
}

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
    let rules = row["rules"].as_array().expect("recorded rule list");
    assert_eq!(rules.len(), 1);
    let rule = &rules[0];
    let mut body = rule.as_object().expect("recorded rule object").clone();
    body.remove("name");
    body.remove("priority");
    let definition = Value::Object(body);
    RuleDefinitionBody::parse(&definition).expect("recorded rule body");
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
    script.recorded_rule = Some(RecordedRule(StoredRule {
        id: Uuid::from_u128(1),
        project_id: None,
        name: rule["name"].as_str().unwrap().into(),
        priority: serde_json::from_value(rule["priority"].clone()).unwrap(),
        definition: Some(definition),
        tags: vec!["default".into()],
        source: "installed".into(),
    }));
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
