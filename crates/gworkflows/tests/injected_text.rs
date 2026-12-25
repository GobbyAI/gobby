//! RED 5160 unit rows 1, 2, 18 and 23: the text a rule's tool call injects matches what the Python
//! formatters return for every recorded case (fixtures/injected_text/cases.json, written by
//! record_cases.py beside it), a shape Python raises on is an error that never quotes the
//! payload, and a record that could not be read, or has no session, shows every item and stages
//! nothing.

use gobby_workflows::engine::injected_text::{
    Malformed, discovery_text, empty_payload, memory_index, review_guidance,
};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::engine::shown_items::ShownItems;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const CASES: &str = include_str!("fixtures/injected_text/cases.json");
const SESSION: Uuid = Uuid::from_u128(0x5160);
/// Text that must never reach an error or a log line.
const PAYLOAD: &str = "synthetic-payload-text";

fn cases(section: &str) -> Vec<Value> {
    let all: Value = serde_json::from_str(CASES).expect("cases.json parses");
    all[section]
        .as_array()
        .unwrap_or_else(|| panic!("cases.json has a {section} list"))
        .clone()
}

fn objects(value: &Value) -> Vec<Map<String, Value>> {
    value
        .as_array()
        .expect("a list")
        .iter()
        .map(|entry| entry.as_object().expect("an object").clone())
        .collect()
}

fn id(case: &Value) -> &str {
    case["id"].as_str().expect("a case id")
}

/// Checks one formatter outcome against the recorded `text`, or the recorded raise.
fn check(case: &Value, tool: &str, outcome: Result<String, Malformed>, failures: &mut Vec<String>) {
    let case_id = id(case);
    match (case.get("text").and_then(Value::as_str), outcome) {
        (Some(expected), Ok(text)) if text == expected => {}
        (Some(expected), Ok(text)) => {
            failures.push(format!("{case_id}: expected {expected:?}, got {text:?}"));
        }
        (Some(_), Err(error)) => failures.push(format!("{case_id}: unexpected error {error}")),
        (None, Err(error)) => {
            if error.tool != tool {
                failures.push(format!("{case_id}: the error names {:?}", error.tool));
            }
        }
        (None, Ok(text)) => {
            failures.push(format!("{case_id}: Python raises, got {text:?}"));
        }
    }
}

/// Row 1 (FAIL at RED: empty text). Every recorded discovery case.
#[test]
fn row_1_every_recorded_discovery_case_matches() {
    let mut failures = Vec::new();
    for case in cases("discovery") {
        let tool = case["tool"].as_str().expect("a tool");
        check(
            &case,
            tool,
            discovery_text(tool, &case["result"]),
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Row 1 (FAIL at RED: empty text). Every recorded memory index, line breaks and a closing tag
/// in content and rationale included.
#[test]
fn row_1_every_recorded_memory_index_matches() {
    let mut failures = Vec::new();
    for case in cases("memory_index") {
        let trigger = case["trigger"].as_str().expect("a trigger");
        let memories = objects(&case["memories"]);
        let outcome = memory_index("surface_memories", trigger, &memories);
        check(&case, "surface_memories", outcome, &mut failures);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Row 1 (FAIL at RED: empty text). Every recorded review guidance, with both labels.
#[test]
fn row_1_every_recorded_review_guidance_matches() {
    let mut failures = Vec::new();
    for case in cases("review_guidance") {
        let label = case["label"].as_str().expect("a label");
        let lessons = objects(&case["lessons"]);
        let tool = "recall_review_lessons_for_files";
        check(
            &case,
            tool,
            review_guidance(tool, &lessons, label),
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Row 1 (FAIL at RED: every payload counts as full). Every recorded empty-payload decision.
#[test]
fn row_1_every_recorded_empty_payload_matches() {
    let failures: Vec<String> = cases("empty_payload")
        .iter()
        .filter(|case| empty_payload(&case["result"]) != case["empty"].as_bool().expect("a flag"))
        .map(|case| id(case).to_owned())
        .collect();
    assert!(failures.is_empty(), "{failures:?}");
}

/// Row 1 and S7 (FAIL at RED: the stub keeps every object). Without a session the filters keep
/// what Python keeps: entries with a usable id, once each.
#[test]
fn row_1_every_recorded_filter_case_matches() {
    let mut failures = Vec::new();
    for case in cases("memory_filter") {
        let entries = case["entries"].as_array().expect("entries");
        let kept = ShownItems::sessionless().new_memories(entries, 5);
        if Value::from(kept.into_iter().map(Value::Object).collect::<Vec<_>>()) != case["kept"] {
            failures.push(format!("memory {}", id(&case)));
        }
    }
    for case in cases("lesson_filter") {
        let entries = case["entries"].as_array().expect("entries");
        let kept = ShownItems::sessionless().new_lessons(entries);
        if Value::from(kept.into_iter().map(Value::Object).collect::<Vec<_>>()) != case["kept"] {
            failures.push(format!("lesson {}", id(&case)));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

/// Row 2 (FAIL at RED: no error). A shape Python raises on, and a container where Python
/// expects text (decision 4), is an error that names the tool and quotes no payload.
#[test]
fn row_2_a_malformed_result_is_an_error_without_payload_text() {
    let lesson = |field: &str| {
        let mut lesson = Map::new();
        lesson.insert(field.to_owned(), json!([PAYLOAD]));
        lesson
    };
    let outcomes = [
        (
            "list_tools",
            discovery_text("list_tools", &json!({"tools": [PAYLOAD]})),
        ),
        (
            "search_skills",
            discovery_text(
                "search_skills",
                &json!({"results": [{"skill_name": PAYLOAD, "score": PAYLOAD}]}),
            ),
        ),
        (
            "recall_review_lessons_for_files",
            review_guidance(
                "recall_review_lessons_for_files",
                &[lesson("do")],
                "matched file",
            ),
        ),
        (
            "recall_review_lessons_by_class",
            review_guidance(
                "recall_review_lessons_by_class",
                &[lesson("principle")],
                "matched lesson class",
            ),
        ),
    ];
    for (tool, outcome) in outcomes {
        let error = outcome.expect_err(tool);
        assert_eq!(error.tool, tool);
        let text = error.to_string();
        assert!(text.contains(tool), "{text}");
        assert!(!text.contains(PAYLOAD), "{text}");
    }
}

/// A surfacing result of two memories, and a lesson result of one.
fn memories() -> Value {
    json!({"memories": [
        {"id": "memory-a", "content": "First memory."},
        {"id": "memory-b", "content": "Second memory."},
    ]})
}

fn lessons() -> Value {
    json!({"lessons": [{"memory_id": "lesson-a", "do": "Check the lesson."}]})
}

/// Row 18, C5 and S7 (FAIL at RED: text missing). A record that could not be read, or has no
/// session, shows every item and stages nothing at all, the sequence included.
#[test]
fn row_18_an_unread_or_sessionless_record_shows_items_and_stages_nothing() {
    for (case, mut record) in [
        ("unread", ShownItems::unread(SESSION)),
        ("sessionless", ShownItems::sessionless()),
    ] {
        let index = record
            .inline_text("gobby-memory", "surface_memories", &memories())
            .expect("formats")
            .unwrap_or_default();
        assert!(index.contains("First memory."), "{case}: {index:?}");
        assert!(index.contains("Second memory."), "{case}: {index:?}");
        let guidance = record
            .inline_text(
                "gobby-review-learning",
                "recall_review_lessons_for_files",
                &lessons(),
            )
            .expect("formats")
            .unwrap_or_default();
        assert!(
            guidance.contains("Check the lesson"),
            "{case}: {guidance:?}"
        );
        assert!(record.take_staged() == StagedEffects::default(), "{case}");
    }
}

/// Row 8 at the record (FAIL at RED: text missing). A read record stages what it shows, and a
/// second call of the same delivery leaves out what the first showed.
#[test]
fn row_8_a_record_leaves_out_what_its_delivery_already_showed() {
    let mut record = ShownItems::read(SESSION, Map::new());
    let first = record
        .inline_text("gobby-memory", "surface_memories", &memories())
        .expect("formats");
    assert!(first.is_some_and(|text| text.contains("First memory.")));
    let second = record
        .inline_text("gobby-memory", "surface_memories", &memories())
        .expect("formats");
    assert_eq!(second, None, "both memories were shown by the first call");
    let staged = record.take_staged();
    assert_eq!(staged.session_id, Some(json!(SESSION.to_string())));
    assert_eq!(
        staged.session_variables,
        Some(json!({"_memory_surface_seq": 2}))
    );
    assert_eq!(
        staged.append_set_variables,
        Some(json!({"surfaced_memory_ids": ["memory-a@1", "memory-b@1"]}))
    );
}

/// Row 23, H2 (FAIL at RED: text missing). A truthy object result of the stale-helper cancel
/// tool injects nothing inline (mcp_injections.py:480-487); the same result from another tool is
/// formatted.
#[test]
fn row_23_a_stale_helper_cancel_result_injects_nothing() {
    let case = cases("discovery")
        .into_iter()
        .find(|case| id(case) == "other-object")
        .expect("the other-object case");
    let expected = case["text"].as_str().expect("recorded text");
    let mut record = ShownItems::read(SESSION, Map::new());

    let control = record
        .inline_text("synthetic-server", "synthetic_tool", &case["result"])
        .expect("formats")
        .unwrap_or_default();
    assert!(control.contains(expected), "{control:?}");

    let skipped = record
        .inline_text("gobby-agents", "cancel_stale_helpers", &case["result"])
        .expect("formats");
    assert_eq!(skipped, None);
}
