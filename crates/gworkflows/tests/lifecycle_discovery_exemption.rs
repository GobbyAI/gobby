//! BeforeTool discovery preserves access to the catalog after hard enforcement.

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::pass::CheckoutHelpers;
use gobby_workflows::event::{HookDecision, HookEventType, HookResponse, SessionSource};
use lifecycle_fixtures::{NoteGate, ScriptedPass, hook, run_case};
use lifecycle_rewrite::{
    DenialRecord, EnforcementDenial, EnforcementInput, Seams, StepVerdict, ToolEnforcement, object,
    subject,
};
use serde_json::{Map, json};

const RULE_REASON: &str = "Fixture rule declines this tool";
const HARD_REASON: &str = "Fixture hard enforcement declines this tool";
const NOTE: &str = "Fixture pass still supplied context";

fn gated_pass() -> ScriptedPass {
    let mut pass = ScriptedPass {
        gates: vec![NoteGate {
            name: "fixture-discovery-gate".into(),
            reason: RULE_REASON.into(),
        }],
        ..Default::default()
    };
    pass.response
        .add_context([("fixture-pass".into(), NOTE.into())], false);
    pass
}

async fn discovery_response(source: SessionSource, tool: &str) -> HookResponse {
    let mut event = hook(HookEventType::BeforeTool);
    event.source = source;
    event.data = object(json!({"tool_name": tool, "tool_input": {}}));
    let mut pass = gated_pass();
    let result = run_case(&subject(Seams::default()), &event, &Map::new(), &mut pass)
        .await
        .expect("evaluate discovery fixture");

    assert_eq!(pass.reads.len(), 1, "discovery runs the ordinary pass");
    assert_eq!(result.response.context.as_deref(), Some(NOTE));
    result.response
}

#[tokio::test]
async fn claude_catalog_loader_survives_a_rule_block() {
    let response = discovery_response(SessionSource::Claude, "ToolSearch").await;
    assert_eq!(response.decision, HookDecision::Allow);
    assert_eq!(response.reason, None);
}

#[tokio::test]
async fn grok_catalog_search_survives_a_rule_block() {
    let response = discovery_response(SessionSource::Grok, "search_tool").await;
    assert_eq!(response.decision, HookDecision::Allow);
    assert_eq!(response.reason, None);
}

#[tokio::test]
async fn gobby_schema_lookup_survives_a_rule_block() {
    let response = discovery_response(SessionSource::Codex, "mcp__gobby__get_tool_schema").await;
    assert_eq!(response.decision, HookDecision::Allow);
    assert_eq!(response.reason, None);
}

#[tokio::test]
async fn gobby_tool_inventory_survives_a_rule_block() {
    let response = discovery_response(SessionSource::Codex, "mcp__gobby__list_tools").await;
    assert_eq!(response.decision, HookDecision::Allow);
    assert_eq!(response.reason, None);
}

#[tokio::test]
async fn ordinary_and_untrusted_tool_identities_keep_the_rule_block() {
    let cases = [
        (SessionSource::Claude, "FixtureOrdinaryTool"),
        (SessionSource::Codex, "ToolSearch"),
        (SessionSource::Claude, "search_tool"),
        (SessionSource::Claude, "mcp__fixture__ToolSearch"),
        (SessionSource::Codex, "mcp__fixture__list_tools"),
        (SessionSource::Codex, "list_tools"),
        (SessionSource::Codex, "mcp__gobby__search_tools"),
    ];
    for (source, tool) in cases {
        let mut event = hook(HookEventType::BeforeTool);
        event.source = source;
        event.data = object(json!({"tool_name": tool, "tool_input": {}}));
        let mut pass = gated_pass();
        let result = run_case(&subject(Seams::default()), &event, &Map::new(), &mut pass)
            .await
            .expect("evaluate non-exempt fixture");

        assert_eq!(pass.reads.len(), 1, "{source:?}: {tool}");
        assert_eq!(
            result.response.decision,
            HookDecision::Block,
            "{source:?}: {tool}"
        );
        assert!(
            result
                .response
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains(RULE_REASON))
        );
    }
}

#[tokio::test]
async fn qualified_gobby_discovery_requires_a_bound_tool_identity() {
    const LIST: &str = "mcp__gobby__list_tools";
    const SCHEMA: &str = "mcp__gobby__get_tool_schema";
    let cases = [
        (
            SessionSource::Grok,
            LIST,
            Some("mcp_gobby_list_tools"),
            HookDecision::Allow,
        ),
        (
            SessionSource::Grok,
            LIST,
            Some("list_tools"),
            HookDecision::Block,
        ),
        (SessionSource::Grok, LIST, Some(SCHEMA), HookDecision::Block),
        (SessionSource::Grok, LIST, None, HookDecision::Block),
        (SessionSource::Agy, LIST, Some(SCHEMA), HookDecision::Block),
        (
            SessionSource::Codex,
            "FixtureOrdinaryTool",
            Some(LIST),
            HookDecision::Block,
        ),
    ];
    for (source, tool, original, expected) in cases {
        let mut event = hook(HookEventType::BeforeTool);
        event.source = source;
        event.data = object(json!({"tool_name": tool, "tool_input": {}}));
        if let Some(original) = original {
            event
                .metadata
                .insert("original_tool_name".into(), json!(original));
        }
        let mut pass = gated_pass();
        let result = run_case(&subject(Seams::default()), &event, &Map::new(), &mut pass)
            .await
            .expect("evaluate original tool identity fixture");

        assert_eq!(pass.reads.len(), 1, "{source:?}: {tool} from {original:?}");
        assert_eq!(result.response.context.as_deref(), Some(NOTE));
        assert_eq!(
            result.response.decision, expected,
            "{source:?}: {tool} from {original:?}"
        );
    }
}

#[derive(Clone, Copy)]
enum HardRefusal {
    Agent,
    Step,
}

fn fixture_denial() -> EnforcementDenial {
    EnforcementDenial {
        rule_name: "fixture-hard-enforcement",
        reason: HARD_REASON.into(),
        record: DenialRecord::default(),
    }
}

impl ToolEnforcement for HardRefusal {
    fn agent<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>> {
        Box::pin(async move { Ok(matches!(self, Self::Agent).then(fixture_denial)) })
    }

    fn step<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        Box::pin(async move {
            Ok(StepVerdict {
                denial: matches!(self, Self::Step).then(fixture_denial),
                ..Default::default()
            })
        })
    }
}

#[tokio::test]
async fn discovery_remains_subject_to_agent_and_step_denials() {
    let mut event = hook(HookEventType::BeforeTool);
    event.source = SessionSource::Claude;
    event.data = object(json!({"tool_name": "ToolSearch", "tool_input": {}}));
    for refusal in [HardRefusal::Agent, HardRefusal::Step] {
        let lifecycle = subject(Seams {
            enforcement: Arc::new(refusal),
            ..Default::default()
        });
        let mut pass = gated_pass();
        let result = run_case(&lifecycle, &event, &Map::new(), &mut pass)
            .await
            .expect("evaluate hard refusal fixture");

        assert!(
            pass.reads.is_empty(),
            "hard enforcement precedes the rule pass"
        );
        assert_eq!(result.response.decision, HookDecision::Block);
        assert!(
            result
                .response
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains(HARD_REASON))
        );
    }
}
