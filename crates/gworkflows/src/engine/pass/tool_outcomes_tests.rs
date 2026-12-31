use gobby_core::hook_ledger::EpochScope;
use serde_json::{Map, Value as Json, json};

use super::{HelperContext, HelperHost, PassInput, PassScope, RuleTriggerEvent, ToolClassPolicy};
use crate::condition::value::Value;
use crate::condition::{
    Args, Cause, Condition, ConditionError, Deterministic, HelperError, HelperFuture,
};
use crate::engine::compiled::rule_functions;
use crate::seams::{CheckoutReads, LocalCheckout, memory::ScriptedCheckout};

#[derive(serde::Deserialize)]
struct PythonAnswer {
    value: bool,
}

#[derive(serde::Deserialize)]
struct OpenToolErrorCase {
    label: String,
    tool: Json,
    arguments_repr: String,
    record: Json,
    python: PythonAnswer,
}

#[derive(serde::Deserialize)]
struct ToolOutcomeCase {
    label: String,
    data: Map<String, Json>,
    metadata: Map<String, Json>,
    succeeded: PythonAnswer,
    failed: PythonAnswer,
}

#[derive(serde::Deserialize)]
struct ToolHelperCases {
    open_tool_error: Vec<OpenToolErrorCase>,
    outcomes: Vec<ToolOutcomeCase>,
}

fn tool_helper_cases() -> ToolHelperCases {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/rule_1h/tool_outcome_helpers.json"
    )))
    .expect("Python tool helper oracle")
}

struct NoHostHelpers;

impl HelperHost for NoHostHelpers {
    fn has_function(&self, _: &str) -> bool {
        false
    }

    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        Err(HelperError::UnavailableReader)
    }

    fn call<'a>(&'a self, _: HelperContext<'a>, name: &'a str, _: Args) -> HelperFuture<'a> {
        panic!("tool outcome helper fell through to the host: {name}");
    }
}

pub(super) async fn evaluate(
    expression: &str,
    data: &Map<String, Json>,
    metadata: &Map<String, Json>,
    variables: &Map<String, Json>,
) -> Result<Value, ConditionError> {
    evaluate_with_facts(expression, data, metadata, &Map::new(), variables).await
}

pub(super) async fn evaluate_with_facts(
    expression: &str,
    data: &Map<String, Json>,
    metadata: &Map<String, Json>,
    facts: &Map<String, Json>,
    variables: &Map<String, Json>,
) -> Result<Value, ConditionError> {
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let empty = Map::new();
    let input = PassInput {
        triggers: &[RuleTriggerEvent::AfterTool],
        event_type: RuleTriggerEvent::AfterTool.as_str(),
        project_id: None,
        project_path: None,
        data,
        metadata,
        variables: &empty,
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &NoHostHelpers,
        path_host: None,
        can_rewrite_input: false,
    };
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
    let event = super::context::event_value(&input, None, None);
    let mut scope = PassScope {
        input: &input,
        facts,
        variables,
        event: &event,
        reads: &mut reads,
        session_queries: None,
        task_queries: None,
        source: None,
    };
    Condition::prepare(expression, &rule_functions)
        .expect("test condition prepares")
        .evaluate(&mut scope)
        .await
}

#[test]
fn rule_event_projection_reads_prepared_fields_without_raw_authority_fallback() {
    use crate::event::{HookEvent, HookEventType, HookLifecycle, SessionSource};
    use gobby_core::json::Json as PythonJson;

    let project = uuid::Uuid::from_u128(42);
    let data = Map::from_iter([
        ("project_id".into(), json!("unverified")),
        ("tool_name".into(), json!("Bash")),
    ]);
    let metadata = Map::from_iter([("project_id".into(), json!("unverified"))]);
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let input = PassInput {
        triggers: &[RuleTriggerEvent::BeforeTool],
        event_type: RuleTriggerEvent::BeforeTool.as_str(),
        project_id: Some(project),
        project_path: None,
        data: &data,
        metadata: &metadata,
        variables: &Map::new(),
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &NoHostHelpers,
        path_host: None,
        can_rewrite_input: false,
    };
    let hook = HookEvent {
        event_type: HookEventType::BeforeTool,
        session_id: "canonical-external-session".into(),
        source: SessionSource::Grok,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Map::new(),
        machine_id: Some("prepared-machine".into()),
        cwd: Some("/fixture/worktree".into()),
        user_id: Some("prepared-user".into()),
        project_id: Some("event-project-is-not-authority".into()),
        task_id: Some("prepared-task".into()),
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: HookLifecycle::from_wire(&[
            (
                "turn_disposition".into(),
                PythonJson::Str("completed".into()),
            ),
            ("wait_kind".into(), PythonJson::Str("input".into())),
            ("wait_token".into(), PythonJson::Str("fixture-wait".into())),
            ("wait_resolution".into(), PythonJson::Str("resumed".into())),
            (
                "provider_turn_key".into(),
                PythonJson::Str("fixture-turn".into()),
            ),
            (
                "request_id".into(),
                PythonJson::Str("fixture-request".into()),
            ),
            ("protocol_cursor".into(), PythonJson::Int("9".into())),
        ])
        .expect("fixture lifecycle is valid"),
    };

    let event = super::context::event_value(&input, Some(&hook), Some("grok"));
    assert_eq!(
        event,
        json!({
            "event_type": "before_tool", "data": data, "metadata": metadata, "source": "grok",
            "project_id": project, "session_id": "canonical-external-session",
            "timestamp": "1970-01-01 00:00:00+00:00", "machine_id": "prepared-machine",
            "cwd": "/fixture/worktree", "user_id": "prepared-user", "task_id": "prepared-task",
            "workflow_id": null, "turn_disposition": "completed", "wait_kind": "input",
            "wait_token": "fixture-wait", "wait_resolution": "resumed",
            "provider_turn_key": "fixture-turn", "request_id": "fixture-request",
            "protocol_cursor": 9,
        })
    );
}

#[tokio::test]
async fn tool_outcome_helpers_resolve_the_current_event() {
    let mut mismatches = Vec::new();
    for case in tool_helper_cases().outcomes {
        for (expression, expected) in [
            ("tool_call_succeeded()", case.succeeded.value),
            ("tool_call_failed()", case.failed.value),
        ] {
            let actual = evaluate(expression, &case.data, &case.metadata, &Map::new()).await;
            if !matches!(&actual, Ok(Value::Bool(answer)) if *answer == expected) {
                mismatches.push((case.label.clone(), expression, expected, actual));
            }
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn tool_outcome_helpers_match_open_errors_by_typed_arguments() {
    let mut mismatches = Vec::new();
    for case in tool_helper_cases().open_tool_error {
        let arguments = match case.label.as_str() {
            "nested_values_view" => "{'selector': {'k': 'leaf'}.values()}",
            "nested_nan" => "{'selector': 1e999 - 1e999}",
            "nested_infinity" => "{'selector': 1e999}",
            _ => &case.arguments_repr,
        };
        let call = format!("has_open_tool_error(variables.fixture_tool, {arguments})");
        let variables = Map::from_iter([
            ("fixture_tool".to_owned(), case.tool),
            ("open_tool_errors".to_owned(), json!([case.record])),
        ]);
        // Python converts these inputs while deriving the target hash. The native
        // helper refuses them explicitly, including when the rule negates the answer.
        let must_refuse = matches!(
            case.label.as_str(),
            "nested_bytes"
                | "nested_complex"
                | "nested_values_view"
                | "nested_nan"
                | "nested_infinity"
                | "nested_wide_integer"
                | "tuple_at_hash_depth_matches_tuple"
                | "tuple_at_hash_depth_differs_from_list"
        );
        for (expression, expected) in [
            (call.clone(), case.python.value),
            (format!("not {call}"), !case.python.value),
        ] {
            let actual = evaluate(&expression, &Map::new(), &Map::new(), &variables).await;
            let agrees = if must_refuse {
                matches!(
                    &actual,
                    Err(ConditionError::Deterministic(Deterministic {
                        cause: Cause::Helper,
                        reason: "helper raised",
                    }))
                )
            } else {
                matches!(&actual, Ok(Value::Bool(answer)) if *answer == expected)
            };
            if !agrees {
                mismatches.push((
                    case.label.clone(),
                    expression,
                    expected,
                    must_refuse,
                    actual,
                ));
            }
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}
