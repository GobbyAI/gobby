//! Codex item normalization against Python `item_normalization.py` outputs.
//!
//! The oracle `fixtures/codex_items.json` was captured with literal inputs through
//! `uv run --no-sync python -I`, with Python's display normalizer replaced by a stub that
//! sets `_display_normalized`, the same as the synthetic normalizer below. Python's own
//! `tool_input_error` ran unchanged; `tool_input_error` below reads the same marker.

use std::convert::Infallible;
use std::sync::LazyLock;

use gobby_chat::codex_items::{
    build_pre_tool_lifecycle_payload, build_tool_event_data, codex_command_input,
    extract_completed_item_payload, looks_like_tool_item, parse_mcp_arguments,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

static ORACLE: LazyLock<Oracle> = LazyLock::new(|| {
    serde_json::from_str(include_str!("fixtures/codex_items.json")).expect("Python oracle")
});

#[derive(Deserialize)]
struct Oracle {
    tool_map: Map<String, Value>,
    extract_completed_item_payload: Vec<Case>,
    looks_like_tool_item: Vec<Case>,
    codex_command_input: Vec<Case>,
    parse_mcp_arguments: Vec<Case>,
    build_tool_event_data: Vec<Case>,
    build_tool_event_data_no_map: Vec<Case>,
    build_pre_tool_lifecycle_payload: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    input: Value,
    output: Option<Value>,
    raises: Option<String>,
}

impl Case {
    fn object(&self) -> &Map<String, Value> {
        self.input.as_object().expect("object input")
    }

    fn expected(&self) -> (&str, Value) {
        assert!(self.raises.is_none(), "{} raised in Python", self.name);
        (&self.name, self.output.clone().unwrap_or(Value::Null))
    }
}

fn tool_map() -> Vec<(&'static str, &'static str)> {
    ORACLE
        .tool_map
        .iter()
        .map(|(from, to)| (from.as_str(), to.as_str().expect("string target")))
        .collect()
}

fn display_stub(data: &mut Map<String, Value>) -> Result<(), Infallible> {
    data.insert("_display_normalized".to_owned(), Value::Bool(true));
    Ok(())
}

/// Python `_normalization_tool_input.tool_input_error`, returning the marker's field.
fn tool_input_error(data: &Map<String, Value>) -> Option<String> {
    let marker = data.get("tool_input_error")?.as_object()?;
    let field = marker.get("field")?.as_str()?;
    let code = marker.get("code")?.as_str()?;
    (marker.len() == 2
        && ["tool_input", "toolArgs", "parameters", "args"].contains(&field)
        && ["invalid_json", "non_object_json", "non_object"].contains(&code))
    .then(|| field.to_owned())
}

#[test]
fn extract_completed_item_payload_matches_python() {
    let cases = &ORACLE.extract_completed_item_payload;
    let actual: Vec<_> = cases
        .iter()
        .map(|case| {
            (
                case.name.as_str(),
                Value::Object(extract_completed_item_payload(case.object())),
            )
        })
        .collect();
    let expected: Vec<_> = cases.iter().map(Case::expected).collect();
    assert_eq!(actual, expected);
}

/// Python raises `TypeError` for a dict or list item type (`unhashable_*` cases); the
/// native check treats such a type as not a tool type (named difference).
#[test]
fn looks_like_tool_item_matches_python() {
    let cases = &ORACLE.looks_like_tool_item;
    let actual: Vec<_> = cases
        .iter()
        .map(|case| {
            (
                case.name.as_str(),
                Value::Bool(looks_like_tool_item(case.object())),
            )
        })
        .collect();
    let expected: Vec<_> = cases
        .iter()
        .map(|case| match &case.raises {
            Some(error) => {
                assert_eq!(error, "TypeError", "{}", case.name);
                assert!(case.name.starts_with("unhashable_"), "{}", case.name);
                (case.name.as_str(), Value::Bool(false))
            }
            None => case.expected(),
        })
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(cases.iter().filter(|case| case.raises.is_some()).count(), 2);
}

#[test]
fn codex_command_input_matches_python() {
    let cases = &ORACLE.codex_command_input;
    let actual: Vec<_> = cases
        .iter()
        .map(|case| {
            (
                case.name.as_str(),
                Value::Object(codex_command_input(case.object())),
            )
        })
        .collect();
    let expected: Vec<_> = cases.iter().map(Case::expected).collect();
    assert_eq!(actual, expected);
}

#[test]
fn parse_mcp_arguments_matches_python() {
    let cases = &ORACLE.parse_mcp_arguments;
    let actual: Vec<_> = cases
        .iter()
        .map(|case| {
            (
                case.name.as_str(),
                Value::Object(parse_mcp_arguments(&case.input)),
            )
        })
        .collect();
    let expected: Vec<_> = cases.iter().map(Case::expected).collect();
    assert_eq!(actual, expected);
}

#[test]
fn build_tool_event_data_matches_python() {
    let map = tool_map();
    let cases = &ORACLE.build_tool_event_data;
    let actual: Vec<_> = cases
        .iter()
        .map(|case| {
            let data = build_tool_event_data(case.object(), &map, display_stub);
            (case.name.as_str(), Value::Object(data.expect("infallible")))
        })
        .collect();
    let expected: Vec<_> = cases.iter().map(Case::expected).collect();
    assert_eq!(actual, expected);
}

#[test]
fn build_tool_event_data_without_map_matches_python() {
    let cases = &ORACLE.build_tool_event_data_no_map;
    let actual: Vec<_> = cases
        .iter()
        .map(|case| {
            let data = build_tool_event_data(case.object(), &[], display_stub);
            (case.name.as_str(), Value::Object(data.expect("infallible")))
        })
        .collect();
    let expected: Vec<_> = cases.iter().map(Case::expected).collect();
    assert_eq!(actual, expected);
}

#[test]
fn build_pre_tool_lifecycle_payload_matches_python() {
    let map = tool_map();
    let cases = &ORACLE.build_pre_tool_lifecycle_payload;
    let actual: Vec<_> = cases
        .iter()
        .map(|case| {
            let payload = build_pre_tool_lifecycle_payload(
                case.object(),
                &map,
                display_stub,
                tool_input_error,
            )
            .expect("infallible");
            let payload = payload.map_or(Value::Null, |(name, input)| json!([name, input]));
            (case.name.as_str(), payload)
        })
        .collect();
    let expected: Vec<_> = cases.iter().map(Case::expected).collect();
    assert_eq!(actual, expected);
}

/// Python normalizes display fields last, after `item_id`, `item_type` and `status`.
#[test]
fn display_normalizer_sees_the_finished_event() {
    let item = json!({"type": "commandExecution", "id": "i1", "command": "ls"});
    let mut seen = None;
    let data = build_tool_event_data(item.as_object().expect("object"), &[], |data| {
        seen = Some(data.clone());
        Ok::<(), Infallible>(())
    })
    .expect("infallible");
    let seen = seen.expect("normalizer ran");
    assert_eq!(seen, data);
    for key in [
        "item_id",
        "item_type",
        "status",
        "tool_name",
        "tool_input",
        "tool_response",
    ] {
        assert!(
            seen.contains_key(key),
            "{key} missing before display normalization"
        );
    }
}

#[test]
fn display_normalizer_error_propagates() {
    let item = json!({"type": "commandExecution", "command": "ls"});
    let item = item.as_object().expect("object");
    let error = build_tool_event_data(item, &[], |_| Err("checkout read failed"));
    assert_eq!(error, Err("checkout read failed"));
    let params = json!({"item": item});
    let error = build_pre_tool_lifecycle_payload(
        params.as_object().expect("object"),
        &[],
        |_| Err("checkout read failed"),
        tool_input_error,
    );
    assert_eq!(error, Err("checkout read failed"));
}
