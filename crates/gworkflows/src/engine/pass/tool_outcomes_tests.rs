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
    let mut scope = PassScope {
        input: &input,
        facts,
        variables,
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
