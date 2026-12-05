//! The offload decision, the serializer paths and the envelopes of
//! `gobby_core::tool_results::envelope`, pinned to Python's `ToolResultOffloader`.
//!
//! `tests/contracts/gw2/test_gw2_vectors.py` writes `fixtures/gw2/offload.json` by running
//! each case through Python's real `maybe_offload` (with scripted store, database and search
//! fakes) and asserts the committed file is unchanged. Every expected value here is Python's
//! answer:
//! - `decision` is what Python returned: the result itself (`inline`), the too-large
//!   envelope, or a stored or store-failure envelope (`store`);
//! - `failed` is Python's `classify_raw_tool_result` status for the case, the input `decide`
//!   takes from its caller;
//! - `envelope.json` is `json.dumps(envelope)` of the envelope Python returned, built from the
//!   recorded `stored_chars`, `result_id` and `matches`.
//!
//! A `CallToolResult` is given as its `model_dump(mode="json", by_alias=True)` form, and any
//! other result as the JSON value itself, each parsed with `Json::parse` so key order and
//! integer digits survive. Each case's `form` is Python's `isinstance` answer, the
//! `ResultForm` the native caller states.

use std::fmt::Debug;
use std::sync::LazyLock;

use gobby_core::json::{Json, PYTHON, dumps};
use gobby_core::tool_results::config::OffloadConfig;
use gobby_core::tool_results::envelope::{
    IntentMatch, OffloadDecision, ResultForm, build_envelope, decide, serialize_success_result,
    too_large_envelope,
};
use serde_json::Value;

const FIXTURE: &str = include_str!("fixtures/gw2/offload.json");

static PARSED: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(FIXTURE).expect("offload.json parses"));

/// The groups whose cases pin one `decide` gate each, with a stored control beside it.
const DECISION_GROUPS: [&str; 8] = [
    "disabled",
    "mandatory_exemption",
    "configured_exemption",
    "failed",
    "non_text",
    "handoff",
    "threshold",
    "too_large",
];

/// How much of each side a failure message shows; envelopes run to thousands of characters.
const SHOWN_CHARS: usize = 240;

fn fixture() -> &'static Value {
    &PARSED
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("fixture value lacks string field {key}: {value}"))
}

fn size(value: &Value, key: &str) -> usize {
    let number = value[key]
        .as_u64()
        .unwrap_or_else(|| panic!("fixture value lacks integer field {key}: {value}"));
    usize::try_from(number).expect("fixture integer fits usize")
}

fn input(case: &Value) -> Json {
    let raw = text(case, "input_json");
    Json::parse(raw).unwrap_or_else(|error| panic!("input_json does not parse: {error}"))
}

/// The case's `form`: Python's `isinstance(result, CallToolResult)` answer for its input.
fn form(case: &Value) -> ResultForm {
    match text(case, "form") {
        "call_tool_result" => ResultForm::CallToolResult,
        "plain" => ResultForm::Plain,
        other => panic!("fixture form is neither call_tool_result nor plain: {other}"),
    }
}

fn config(name: &str) -> OffloadConfig {
    let values = &fixture()["configs"][name];
    assert!(values.is_object(), "fixture has no config {name}");
    OffloadConfig {
        enabled: values["enabled"].as_bool().expect("enabled is a boolean"),
        threshold_chars: size(values, "threshold_chars"),
        max_envelope_chars: size(values, "max_envelope_chars"),
        preview_chars: size(values, "preview_chars"),
        chunk_chars: size(values, "chunk_chars"),
        max_stored_chars: size(values, "max_stored_chars"),
        intent_match_limit: size(values, "intent_match_limit"),
        retention_days: u32::try_from(size(values, "retention_days")).expect("days fit u32"),
        exempt_tools: values["exempt_tools"]
            .as_array()
            .expect("exempt_tools is an array")
            .iter()
            .map(|pattern| pattern.as_str().expect("pattern is a string").to_string())
            .collect(),
    }
}

fn cases_where(keep: impl Fn(&Value) -> bool, what: &str) -> Vec<Value> {
    let cases: Vec<Value> = fixture()["cases"]
        .as_array()
        .expect("fixture has a cases list")
        .iter()
        .filter(|case| keep(case))
        .cloned()
        .collect();
    assert!(!cases.is_empty(), "fixture has no cases for {what}");
    cases
}

fn group_cases(group: &str) -> Vec<Value> {
    cases_where(|case| case["group"] == group, group)
}

struct Mismatch<T> {
    name: String,
    expected: T,
    actual: T,
}

fn shown(value: &impl Debug) -> String {
    let full = format!("{value:?}");
    match full.char_indices().nth(SHOWN_CHARS) {
        Some((cut, _)) => format!("{}...", &full[..cut]),
        None => full,
    }
}

/// The failing case names, and the first mismatch spelled out for the assertion message.
struct Failures {
    names: Vec<String>,
    first: String,
}

fn failures<T: Debug>(mismatches: Vec<Mismatch<T>>) -> Failures {
    let first = mismatches
        .first()
        .map(|m| {
            format!(
                "{}: expected {}, got {}",
                m.name,
                shown(&m.expected),
                shown(&m.actual)
            )
        })
        .unwrap_or_default();
    Failures {
        names: mismatches.into_iter().map(|m| m.name).collect(),
        first,
    }
}

#[derive(Debug, PartialEq)]
struct DecisionView {
    decision: String,
    content_kind: Option<String>,
    total_chars: Option<usize>,
}

fn view(decision: &OffloadDecision) -> DecisionView {
    let (name, serialized) = match decision {
        OffloadDecision::Inline => ("inline", None),
        OffloadDecision::Store(serialized) => ("store", Some(serialized)),
        OffloadDecision::TooLarge(serialized) => ("too_large", Some(serialized)),
    };
    DecisionView {
        decision: name.to_string(),
        content_kind: serialized.map(|s| s.content_kind.to_string()),
        total_chars: serialized.map(|s| s.text.chars().count()),
    }
}

fn expected_view(case: &Value) -> DecisionView {
    DecisionView {
        decision: text(case, "decision").to_string(),
        content_kind: case["content_kind"].as_str().map(str::to_string),
        total_chars: case["total_chars"]
            .as_u64()
            .map(|n| usize::try_from(n).expect("fixture integer fits usize")),
    }
}

fn decide_failures(cases: &[Value]) -> Failures {
    failures(
        cases
            .iter()
            .filter_map(|case| {
                let failed = case["failed"].as_bool().expect("failed is a boolean");
                let actual = view(&decide(
                    &config(text(case, "config")),
                    text(case, "server"),
                    text(case, "tool"),
                    &input(case),
                    form(case),
                    failed,
                ));
                let expected = expected_view(case);
                (actual != expected).then(|| Mismatch {
                    name: text(case, "name").to_string(),
                    expected,
                    actual,
                })
            })
            .collect(),
    )
}

#[test]
fn decide_keeps_a_disabled_config_inline() {
    let failures = decide_failures(&group_cases("disabled"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn decide_keeps_every_mandatory_exemption_inline() {
    let failures = decide_failures(&group_cases("mandatory_exemption"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn decide_matches_configured_exemptions_with_fnmatch() {
    let failures = decide_failures(&group_cases("configured_exemption"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn decide_keeps_a_result_the_caller_classified_failed_inline() {
    let cases = group_cases("failed");
    let flagged = cases
        .iter()
        .filter(|case| case["failed"] == Value::Bool(true))
        .count();
    assert_eq!(flagged, 3, "the failed group carries three failed cases");
    let failures = decide_failures(&cases);
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn decide_keeps_non_text_content_inline() {
    let failures = decide_failures(&group_cases("non_text"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn decide_keeps_a_bounded_handoff_inline_at_12000_and_stores_12001() {
    let failures = decide_failures(&group_cases("handoff"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn decide_offloads_strictly_above_the_threshold_in_characters() {
    let failures = decide_failures(&group_cases("threshold"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn decide_answers_too_large_above_the_storage_cap() {
    let failures = decide_failures(&group_cases("too_large"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn decide_stores_every_envelope_case() {
    let cases = cases_where(
        |case| !DECISION_GROUPS.contains(&text(case, "group")),
        "envelope groups",
    );
    let failures = decide_failures(&cases);
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

fn serialize_failures(names: &[&str]) -> Failures {
    let cases = fixture()["serialize"]
        .as_array()
        .expect("fixture has a serialize list");
    failures(
        names
            .iter()
            .filter_map(|name| {
                let case = cases
                    .iter()
                    .find(|case| case["name"] == *name)
                    .unwrap_or_else(|| panic!("fixture has no serialize case {name}"));
                let expected = Ok((
                    text(case, "text").to_string(),
                    text(case, "content_kind").to_string(),
                ));
                let actual = serialize_success_result(&input(case), form(case))
                    .map(|s| (s.text, s.content_kind.to_string()))
                    .map_err(|error| format!("{error:?}"));
                (actual != expected).then(|| Mismatch {
                    name: (*name).to_string(),
                    expected,
                    actual,
                })
            })
            .collect(),
    )
}

#[test]
fn serializer_takes_structured_content_as_json() {
    let failures = serialize_failures(&[
        "structured_content_wins_over_text",
        "empty_structured_content_is_json",
    ]);
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn serializer_joins_text_items_with_newlines() {
    let failures = serialize_failures(&[
        "text_items_join_with_newlines",
        "single_text_item",
        "no_content_items",
    ]);
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn serializer_keeps_a_plain_string_as_text() {
    let failures = serialize_failures(&["plain_string"]);
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn serializer_dumps_every_other_value_with_indent_two() {
    let failures = serialize_failures(&[
        "mapping",
        "list",
        "integer",
        "big_integer",
        "float",
        "boolean",
        "null",
    ]);
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

/// A plain mapping with a `CallToolResult` dump's keys is still a plain result: Python
/// decides with `isinstance`, so the stated form, not the keys, picks the serializer path.
#[test]
fn serializer_dumps_a_plain_mapping_shaped_like_a_call_tool_result_whole() {
    let failures = serialize_failures(&["plain_mapping_shaped_like_a_dump"]);
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

fn intent_matches(envelope: &Value) -> Option<Vec<IntentMatch>> {
    let matches = envelope["matches"].as_array()?;
    Some(
        matches
            .iter()
            .map(|entry| IntentMatch {
                ordinal: size(entry, "ordinal"),
                start: size(entry, "start_offset"),
                end: size(entry, "end_offset"),
                score: entry["score"].as_f64().expect("score is a number"),
                text: text(entry, "content").to_string(),
            })
            .collect(),
    )
}

fn native_envelope(case: &Value) -> Result<String, String> {
    let envelope = &case["envelope"];
    let cfg = config(text(case, "config"));
    let server = text(case, "server");
    let tool = text(case, "tool");
    let total_chars = size(case, "total_chars");
    let serialized =
        serialize_success_result(&input(case), form(case)).map_err(|e| format!("{e:?}"))?;
    let value = if text(envelope, "builder") == "too_large" {
        too_large_envelope(&cfg, server, tool, &serialized, total_chars)
    } else {
        let matches = intent_matches(envelope);
        build_envelope(
            &cfg,
            server,
            tool,
            &serialized,
            total_chars,
            size(envelope, "stored_chars"),
            envelope["result_id"].as_str(),
            matches.as_deref(),
        )
    };
    dumps(&value, PYTHON).map_err(|e| format!("{e:?}"))
}

fn envelope_failures(cases: &[Value]) -> Failures {
    failures(
        cases
            .iter()
            .filter_map(|case| {
                let expected = Ok(text(&case["envelope"], "json").to_string());
                let actual = native_envelope(case);
                (actual != expected).then(|| Mismatch {
                    name: text(case, "name").to_string(),
                    expected,
                    actual,
                })
            })
            .collect(),
    )
}

#[test]
fn stored_envelopes_equal_python() {
    let failures = envelope_failures(&group_cases("stored"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn scalar_and_structure_summaries_equal_python() {
    let failures = envelope_failures(&group_cases("summary"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn preview_is_fitted_like_python() {
    let failures = envelope_failures(&group_cases("preview"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn intent_matches_are_fitted_like_python() {
    let failures = envelope_failures(&group_cases("matches"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn store_failure_envelopes_equal_python() {
    let failures = envelope_failures(&group_cases("store_failure"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn over_budget_envelopes_degrade_like_python() {
    let failures = envelope_failures(&group_cases("degraded"));
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn too_large_envelopes_equal_python() {
    let cases = cases_where(
        |case| case["envelope"]["builder"] == "too_large",
        "too-large envelopes",
    );
    let failures = envelope_failures(&cases);
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn decision_controls_build_python_envelopes() {
    let cases = cases_where(
        |case| {
            DECISION_GROUPS.contains(&text(case, "group")) && case["envelope"]["builder"] == "build"
        },
        "decision controls",
    );
    let failures = envelope_failures(&cases);
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}
