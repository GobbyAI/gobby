//! `canonical_call_tool_input` over gmcp's shared wrapper corpus: the gobby-core
//! canonicalizer's output, projected the way `_call_tool_wrapper.py:220` projects it.

use serde_json::{Map, Value};

use crate::normalize::mcp::canonical_call_tool_input;

const FIELDS: [&str; 5] = [
    "server_name",
    "tool_name",
    "arguments",
    "project_id",
    "intent",
];

/// Python's projection: input keys without `args`, each wrapper field set when present
/// and popped when null; a refused input stays as given.
fn expected(input: &Map<String, Value>, case: &Value) -> Map<String, Value> {
    let Some(output) = case.get("output") else {
        return input.clone();
    };
    let mut canonical: Map<String, Value> = input
        .iter()
        .filter(|(key, _)| *key != "args")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for field in FIELDS {
        match &output[field] {
            Value::Null => {
                canonical.remove(field);
            }
            value => {
                canonical.insert(field.to_owned(), value.clone());
            }
        }
    }
    canonical
}

#[test]
fn call_tool_input_follows_the_shared_wrapper_corpus() {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../gmcp/contracts/call_tool_wrapper_cases.v1.json"
    ))
    .expect("shared corpus");
    assert_eq!(corpus["version"], 1, "supported shared corpus version");
    let cases = corpus["cases"].as_array().expect("case array");
    assert!(cases.iter().any(|case| case.get("error").is_some()));
    assert!(cases.iter().any(|case| case.get("output").is_some()));
    for case in cases {
        let Value::Object(input) = &case["input"] else {
            continue;
        };
        assert_eq!(
            canonical_call_tool_input(input),
            expected(input, case),
            "{}",
            case["name"]
        );
    }
}
