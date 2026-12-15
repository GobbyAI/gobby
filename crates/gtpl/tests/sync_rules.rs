use gobby_templates::rule_digest::{
    canonical_rule_json, compute_definition_hash, resolve_sync_placeholders,
};
use gobby_templates::rule_normalization::{
    normalize_rule_yaml_entry, prepare_rule_definition_for_persist,
};
use serde_json::Value;

mod common;

fn python_oracle() -> Value {
    serde_json::from_str(include_str!("fixtures/rule_sync_oracle.json"))
        .expect("valid Python rule oracle")
}

fn text(value: &Value) -> &str {
    value.as_str().expect("oracle string")
}

#[test]
fn canonical_rule_json_matches_python_utf8_bytes() {
    let oracle = python_oracle();
    for case in oracle["digests"].as_array().unwrap() {
        let actual = canonical_rule_json(text(&case["input"])).unwrap();
        assert_eq!(
            actual.as_bytes(),
            text(&case["canonical"]).as_bytes(),
            "{}",
            case["name"]
        );
    }
}

#[test]
fn canonical_rule_json_preserves_integer_tokens_and_literal_object_keys() {
    let source = r#"{"zero":-0,"wide":184467440737095516160,"object":{"$serde_json::private::Number":"1.5"}}"#;
    let expected = r#"{"object":{"$serde_json::private::Number":"1.5"},"wide":184467440737095516160,"zero":0}"#;
    assert_eq!(canonical_rule_json(source).unwrap(), expected);
}

#[test]
fn canonical_rule_json_matches_python_at_float_midpoints() {
    let source = "[1900065281809176.25,-686465358676932.25,276423260141405.625]";
    let expected = "[1900065281809176.2,-686465358676932.2,276423260141405.62]";
    assert_eq!(canonical_rule_json(source).unwrap(), expected);
}

#[test]
fn rule_hash_and_unresolved_placeholder_replacement_match_python() {
    let oracle = python_oracle();
    for case in oracle["digests"].as_array().unwrap() {
        let input = text(&case["input"]);
        assert_eq!(
            compute_definition_hash(input).unwrap(),
            text(&case["sha256"]),
            "{}",
            case["name"]
        );
        assert_eq!(
            resolve_sync_placeholders(input).unwrap(),
            text(&case["resolved"]),
            "{}",
            case["name"]
        );
    }
}

#[test]
fn grouped_rule_normalization_matches_python_defaults_and_metadata() {
    let oracle = python_oracle();
    for case in oracle["normalization"].as_array().unwrap() {
        let actual = normalize_rule_yaml_entry(
            case["entry"].as_object().unwrap(),
            case["defaults"].as_object().unwrap(),
        )
        .unwrap();
        assert_eq!(&actual.body, case["body"].as_object().unwrap());
        assert_eq!(&actual.metadata, case["metadata"].as_object().unwrap());
    }
}

#[test]
fn rule_metadata_coercion_matches_python() {
    // Recorded from RuleDefinitionMetadata.model_validate with the pinned Python runtime.
    let cases = [
        (serde_json::json!("1_000"), serde_json::json!(1000)),
        (
            serde_json::json!(1_099_511_627_776_i64),
            serde_json::json!(1_099_511_627_776_i64),
        ),
    ];
    for (input, expected) in cases {
        let rule = serde_json::json!({"priority": input, "enabled": "yes"});
        let normalized = normalize_rule_yaml_entry(rule.as_object().unwrap(), &Default::default())
            .expect("Python accepts these coercions");
        assert_eq!(normalized.metadata["priority"], expected);
        assert_eq!(normalized.metadata["enabled"], true);
    }

    let exponent = serde_json::json!({"priority": "1e3"});
    assert_eq!(
        normalize_rule_yaml_entry(exponent.as_object().unwrap(), &Default::default()).unwrap_err(),
        "Invalid rule definition: priority: Input should be a valid integer, unable to parse string as an integer"
    );

    let rule = serde_json::json!({"priority": "1e3", "enabled": "bad", "description": 4});
    let error = normalize_rule_yaml_entry(rule.as_object().unwrap(), &Default::default())
        .expect_err("Python rejects all three fields");
    let description = error
        .find("Input should be a valid string")
        .expect("description error");
    let enabled = error
        .find("Input should be a valid boolean, unable to interpret input")
        .expect("enabled error");
    let priority = error
        .find("Input should be a valid integer, unable to parse string as an integer")
        .expect("priority error");
    assert!(description < enabled && enabled < priority, "{error}");
}

#[test]
fn rule_preparation_matches_python_receipt_disposition() {
    let oracle = python_oracle();
    for case in oracle["normalization"].as_array().unwrap() {
        let actual = prepare_rule_definition_for_persist(
            "synth-rule",
            case["body"].as_object().unwrap().clone(),
        )
        .unwrap();
        assert_eq!(&actual, case["prepared"].as_object().unwrap());
    }
}

#[path = "sync_rules/database.rs"]
mod database;
