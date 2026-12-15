use serde_json::{Map, Value as Json};

use super::tool_outcomes_tests::evaluate;
use crate::condition::value::Value;
use crate::condition::{Cause, ConditionError, Deterministic};

#[derive(serde::Deserialize)]
struct McpConditionCase {
    label: String,
    helper: String,
    variables: Map<String, Json>,
    args: Vec<Json>,
    kwargs: Map<String, Json>,
    python: PythonAnswer,
}

#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum PythonAnswer {
    Value { value: bool },
    Error { error: PythonError },
}

#[derive(Debug, serde::Deserialize)]
enum PythonError {
    TypeError,
}

#[tokio::test]
async fn mcp_conditions_match_python_in_the_rule_pass() {
    let cases: Vec<McpConditionCase> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/rule_1h/mcp_conditions.json"
    )))
    .expect("Python MCP condition oracle");

    let mut mismatches = Vec::new();
    for case in cases {
        let mut arguments: Vec<_> = (0..case.args.len())
            .map(|index| format!("variables.fixture_args[{index}]"))
            .collect();
        arguments.extend(
            case.kwargs
                .keys()
                .map(|name| format!("{name}=variables.fixture_kwargs['{name}']")),
        );
        let expression = format!("{}({})", case.helper, arguments.join(", "));
        let mut variables = case.variables;
        variables.insert("fixture_args".to_owned(), Json::Array(case.args));
        variables.insert("fixture_kwargs".to_owned(), Json::Object(case.kwargs));

        let actual = evaluate(&expression, &Map::new(), &Map::new(), &variables).await;
        let agrees = match &case.python {
            PythonAnswer::Value { value } => {
                matches!(&actual, Ok(Value::Bool(answer)) if answer == value)
            }
            PythonAnswer::Error {
                error: PythonError::TypeError,
            } => matches!(
                &actual,
                Err(ConditionError::Deterministic(Deterministic {
                    cause: Cause::Helper,
                    reason: "helper raised",
                }))
            ),
        };
        if !agrees {
            mismatches.push((case.label, expression, case.python, actual));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn mcp_conditions_ignore_unrelated_deep_servers() {
    let deep =
        (0..=gobby_core::json::MAX_DEPTH).fold(Json::Null, |child, _| Json::Array(vec![child]));
    let variables = serde_json::json!({
        "mcp_calls": {"target": ["tool"], "unrelated": deep},
        "mcp_results": {
            "target": {"tool": {"error": "failure", "field": 1}},
            "unrelated": {"tool": deep},
        },
    });
    let variables = variables.as_object().expect("fixture variables");
    // Literal arguments keep the fixture out of the expression variable bridge.
    for (expression, expected) in [
        ("mcp_called('target', 'tool')", true),
        ("mcp_result_is_null('target', 'tool')", false),
        ("mcp_failed('target', 'tool')", true),
        ("mcp_result_has('target', 'tool', 'field', True)", true),
    ] {
        let actual = evaluate(expression, &Map::new(), &Map::new(), variables).await;
        assert!(
            matches!(&actual, Ok(Value::Bool(answer)) if *answer == expected),
            "{expression}: expected {expected}, got {actual:?}"
        );
    }
}
