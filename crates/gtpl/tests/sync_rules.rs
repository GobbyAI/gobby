use gobby_templates::rule_digest::{
    canonical_rule_json, compute_definition_hash, resolve_sync_placeholders,
};
use gobby_templates::rule_normalization::{
    normalize_rule_yaml_entry, prepare_rule_definition_for_persist,
};
use serde_json::Value;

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
