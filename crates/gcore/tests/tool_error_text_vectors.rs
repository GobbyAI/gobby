//! Golden vectors for `gobby_core::tool_error_text`, pinned to Python's tool error tracker.
//!
//! `tests/contracts/gw2/test_gw2_vectors.py` regenerates `fixtures/gw2/error_text.json` from
//! the Python functions and asserts the committed file is unchanged, so every expected output
//! here is Python's answer for the same input. JSON-valued inputs are kept as text
//! (`input_json`) and parsed with `Json::parse`, so big integers and key order survive.

use gobby_core::json::Json;
use gobby_core::tool_error_text::{
    bounded_identity, canonical_json, digest, extract_error_snippet, render_bounded_identity,
    sanitize_record_text,
};
use serde_json::Value;

const FIXTURE: &str = include_str!("fixtures/gw2/error_text.json");

/// The connection string the Python pin also uses: sanitize redacts nothing.
const DSN_TEXT: &str =
    "postgresql://synthetic_user:synthetic-secret@db.invalid:5432/app connection refused";

#[derive(Debug, PartialEq)]
struct Mismatch {
    input: String,
    expected: String,
    actual: String,
}

fn cases(section: &str) -> Vec<Value> {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("error_text.json parses");
    let cases = fixture[section].as_array().cloned().unwrap_or_default();
    assert!(!cases.is_empty(), "fixture section {section} has no cases");
    cases
}

fn field<'a>(case: &'a Value, key: &str) -> &'a str {
    case[key]
        .as_str()
        .unwrap_or_else(|| panic!("fixture case lacks string field {key}: {case}"))
}

fn text_mismatches(section: &str, function: fn(&str) -> String) -> Vec<Mismatch> {
    cases(section)
        .iter()
        .filter_map(|case| {
            let input = field(case, "input");
            let expected = field(case, "output");
            let actual = function(input);
            (actual != expected).then(|| Mismatch {
                input: input.to_string(),
                expected: expected.to_string(),
                actual,
            })
        })
        .collect()
}

fn json_mismatches(section: &str, function: fn(&Json) -> String) -> Vec<Mismatch> {
    cases(section)
        .iter()
        .filter_map(|case| {
            let input = field(case, "input_json");
            let value = Json::parse(input)
                .unwrap_or_else(|error| panic!("input_json {input} does not parse: {error}"));
            let expected = field(case, "output");
            let actual = function(&value);
            (actual != expected).then(|| Mismatch {
                input: input.to_string(),
                expected: expected.to_string(),
                actual,
            })
        })
        .collect()
}

#[test]
fn sanitize_record_text_matches_python_vectors() {
    let mismatches = text_mismatches("sanitize_record_text", sanitize_record_text);
    assert_eq!(
        mismatches,
        Vec::new(),
        "sanitize_record_text differs from Python on {} cases",
        mismatches.len()
    );
}

#[test]
fn render_bounded_identity_matches_python_vectors() {
    let mismatches = text_mismatches("render_bounded_identity", render_bounded_identity);
    assert_eq!(
        mismatches,
        Vec::new(),
        "render_bounded_identity differs from Python on {} cases",
        mismatches.len()
    );
}

#[test]
fn bounded_identity_matches_python_vectors() {
    let mismatches = text_mismatches("bounded_identity", bounded_identity);
    assert_eq!(
        mismatches,
        Vec::new(),
        "bounded_identity differs from Python on {} cases",
        mismatches.len()
    );
}

#[test]
fn canonical_json_matches_python_vectors() {
    let mismatches = json_mismatches("canonical_json", canonical_json);
    assert_eq!(
        mismatches,
        Vec::new(),
        "canonical_json differs from Python on {} cases",
        mismatches.len()
    );
}

#[test]
fn extract_error_snippet_matches_python_vectors() {
    let mismatches = json_mismatches("extract_error_snippet", extract_error_snippet);
    assert_eq!(
        mismatches,
        Vec::new(),
        "extract_error_snippet differs from Python on {} cases",
        mismatches.len()
    );
}

#[test]
fn sanitize_keeps_a_dsn_unredacted() {
    let pinned = cases("sanitize_record_text")
        .iter()
        .any(|case| field(case, "input") == DSN_TEXT && field(case, "output") == DSN_TEXT);
    assert!(pinned, "the fixture pins the DSN case as unredacted");
    assert_eq!(sanitize_record_text(DSN_TEXT), DSN_TEXT);
}

/// Python `_digest` answers for the same inputs.
#[test]
fn digest_matches_python() {
    for (input, expected) in [("", "e3b0c442"), ("Bash", "d1e9567d"), ("é…#", "4f6c0774")] {
        assert_eq!(digest(input), expected, "{input}");
    }
}
