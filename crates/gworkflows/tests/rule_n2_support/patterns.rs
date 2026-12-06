use serde_json::{Value, json};

use super::rule_n2_support::{Handler, require_handler};

pub(super) const HANDLERS: &[(&str, Handler)] = &[];

fn fixture_rows() -> Vec<Value> {
    let fixture: Value = serde_json::from_str(include_str!("../fixtures/rule_n2/patterns.json"))
        .expect("valid recorded pattern fixture");
    assert_eq!(fixture["cpython_version"], "3.14.3");
    let Value::Array(rows) = fixture["rows"].clone() else {
        panic!("expected recorded pattern rows");
    };
    assert!(!rows.is_empty(), "missing recorded pattern rows");
    rows
}

#[test]
fn compiled_patterns_reuse_and_reject() {
    let compile = require_handler("patterns.compile");
    let search = require_handler("patterns.search");
    let search_injected_fallback_error = require_handler("patterns.search_injected_fallback_error");

    for row in fixture_rows() {
        let id = &row["id"];
        let pattern = &row["pattern"];
        let verbose = &row["verbose"];
        let expected_compile = if row["native_engine"] == "incompatible" {
            json!({"err": "incompatible", "verbose": verbose})
        } else {
            json!({"engine": row["native_engine"], "verbose": verbose})
        };
        assert_eq!(
            compile(&json!({"pattern": pattern})),
            expected_compile,
            "{id}: compile"
        );

        if let Some(matches) = row["native_matches"].as_array() {
            assert!(
                matches.contains(&Value::Bool(true)) && matches.contains(&Value::Bool(false)),
                "{id}: every searchable pattern needs positive and negative cases"
            );
            assert_eq!(
                search(&json!({"pattern": pattern, "subjects": row["subjects"]})),
                json!({"compile_count": 1, "matches": matches}),
                "{id}: searches using one compiled value"
            );
        }
    }

    assert_eq!(
        search_injected_fallback_error(&json!({"pattern": "foo(?=bar)", "subject": "foobar"})),
        json!({"err": "backtrack_limit"})
    );
}

#[test]
fn recorded_pattern_differences_match_locked_engines() {
    let mut measured = 0;
    for row in fixture_rows() {
        let Some(difference) = row["difference"].as_str() else {
            continue;
        };
        measured += 1;
        let pattern = row["pattern"].as_str().expect("recorded pattern");
        let subjects = row["subjects"].as_array().expect("recorded subjects");
        assert_eq!(row["python_compile"], "accepted", "{difference}");
        assert_ne!(row["python_matches"], row["native_matches"], "{difference}");

        match row["native_engine"].as_str() {
            Some("incompatible") => {
                assert!(regex::Regex::new(pattern).is_err(), "{difference}");
                assert!(fancy_regex::Regex::new(pattern).is_err(), "{difference}");
            }
            Some("linear") => {
                let regex = regex::Regex::new(pattern).expect("linear pattern");
                let matches: Vec<_> = subjects
                    .iter()
                    .map(|subject| regex.is_match(subject.as_str().expect("recorded subject")))
                    .collect();
                assert_eq!(json!(matches), row["native_matches"], "{difference}");
            }
            other => panic!("unexpected native engine for {difference}: {other:?}"),
        }
    }
    assert!(measured > 0, "missing recorded engine differences");
}
