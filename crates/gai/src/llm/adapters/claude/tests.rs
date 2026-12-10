use serde_json::{Value, json};

use super::{GenerationError, append_effort, finish, normalize_usage};

#[test]
fn blank_result_is_refused() {
    let stream = br#"{"type":"result","result":"  \n\t"}"#;
    assert!(matches!(
        finish(stream),
        Err(GenerationError::Failed(message)) if message == "Claude returned blank content"
    ));
}

#[test]
fn nonblank_result_is_returned() {
    let stream = br#"{"type":"result","result":" ordinary text "}"#;
    let result = finish(stream).expect("nonblank result succeeds");
    assert_eq!(result.text, " ordinary text ");
}

#[test]
fn effort_appends_cli_pair() {
    let mut args = vec!["--model".into(), "claude-sonnet-4-6".into()];
    append_effort(&mut args, Some("high"));
    assert_eq!(args, ["--model", "claude-sonnet-4-6", "--effort", "high"]);
}

#[test]
fn absent_effort_adds_no_argument() {
    let mut args = vec!["--model".into(), "claude-sonnet-4-6".into()];
    append_effort(&mut args, None);
    assert_eq!(args, ["--model", "claude-sonnet-4-6"]);
}

#[test]
fn usage_copies_input_and_output_aliases() {
    let usage = json!({"input_tokens": 12, "output_tokens": 3});
    assert_eq!(
        normalize_usage(&usage).map(Value::Object),
        Some(json!({
            "input_tokens": 12, "output_tokens": 3,
            "prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15
        }))
    );
}

#[test]
fn usage_preserves_cache_counts_and_adds_them_to_total() {
    let usage = json!({
        "input_tokens": 12, "output_tokens": 3,
        "cache_creation_input_tokens": 7, "cache_read_input_tokens": 5,
    });
    assert_eq!(
        normalize_usage(&usage).map(Value::Object),
        Some(json!({
            "input_tokens": 12, "output_tokens": 3,
            "prompt_tokens": 12, "completion_tokens": 3,
            "cache_creation_input_tokens": 7, "cache_read_input_tokens": 5,
            "total_tokens": 27
        }))
    );
}

#[test]
fn usage_prefers_explicit_canonical_counts() {
    let usage = json!({
        "input_tokens": 12, "output_tokens": 3,
        "prompt_tokens": 8, "completion_tokens": 2, "total_tokens": 22,
        "cache_creation_input_tokens": 4, "cache_read_input_tokens": 1,
    });
    assert_eq!(normalize_usage(&usage).map(Value::Object), Some(usage));
}

#[test]
fn usage_omits_boolean_float_and_string_values() {
    let usage = json!({
        "input_tokens": true, "output_tokens": 2.5,
        "cache_read_input_tokens": "3", "cache_creation_input_tokens": 4,
    });
    assert_eq!(
        normalize_usage(&usage).map(Value::Object),
        Some(json!({"cache_creation_input_tokens": 4, "total_tokens": 4}))
    );
}

#[test]
fn usage_without_integer_counts_is_absent() {
    assert_eq!(normalize_usage(&json!({"other": 42})), None);
    assert_eq!(
        normalize_usage(&json!({
            "input_tokens": true, "output_tokens": 2.5,
            "cache_read_input_tokens": "3", "prompt_tokens": null,
        })),
        None
    );
}
