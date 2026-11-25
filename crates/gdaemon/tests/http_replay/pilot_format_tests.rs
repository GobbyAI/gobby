//! The pilot case format on the Rust side: credential shapes, the target key, seed kinds, the
//! `as_recorded` order, the rank and alias normalizers, and the changed-only form of a denied
//! column. The normalizer vectors are the shared file both engines replay.

use std::path::PathBuf;

use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::corpus::parse_case;
use super::corpus_pilot::{
    BARE_CREDENTIALS, CREDENTIAL_KINDS, INVALID_FORMS, check_pilot_keys, is_known_credential,
};
use super::db_delta::{Row, table_delta};
use super::differential::parse_response_for_case;
use super::normalize::{Window, run_vector};

/// A minimal valid HTTP case; `extra` keys go right after `credential`.
fn case(name: &str, credential: &str, extra: &[(&str, Value)]) -> Value {
    let mut object = Map::new();
    object.insert("schema_version".into(), json!(3));
    object.insert("name".into(), json!(name));
    object.insert("kind".into(), json!("http"));
    object.insert("family".into(), json!("pilot_probe"));
    object.insert("backend".into(), json!("up"));
    object.insert("credential".into(), json!(credential));
    for (key, value) in extra {
        object.insert((*key).into(), value.clone());
    }
    object.insert("ledger_key".into(), json!("HTTP GET /api/auth/status"));
    object.insert(
        "request".into(),
        json!({"method": "GET", "path": "/api/auth/status", "query": {}, "headers": {}, "body": null}),
    );
    object.insert(
        "response".into(),
        json!({"status": 200, "headers": {"content-type": "application/json"}, "body": {}}),
    );
    object.insert("mask".into(), json!([]));
    Value::Object(object)
}

fn row(value: Value) -> Row {
    value.as_object().expect("row object").clone()
}

fn vector_file() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/pilot_normalizer_vectors.json");
    serde_json::from_slice(&std::fs::read(&path).expect("read vectors")).expect("json")
}

fn window_of(file: &Value) -> Window {
    let at = |key: &str| {
        OffsetDateTime::parse(file["window"][key].as_str().expect("bound"), &Rfc3339)
            .expect("window bound is RFC 3339")
    };
    Window {
        start: at("start"),
        end: at("end"),
    }
}

/// Replay every vector whose normalizers name `name` (all vectors for an empty name).
fn replay_vectors(name: &str) -> usize {
    let file = vector_file();
    let window = window_of(&file);
    let mut count = 0;
    for vector in file["vectors"].as_array().expect("vectors") {
        if !vector["normalizers"].to_string().contains(name) {
            continue;
        }
        count += 1;
        let id = vector["id"].as_str().unwrap_or("vector");
        let result = run_vector(vector, &window);
        match vector["expect"].as_str() {
            Some("pass") => match result {
                Ok(normalized) => assert_eq!(normalized, vector["normalized"], "{id}"),
                Err(error) => panic!("{id}: {error}"),
            },
            Some("fail") => {
                let expected = vector["error"]
                    .as_str()
                    .expect("fail vectors name an error");
                match result {
                    Ok(value) => panic!("{id} must fail, got {value}"),
                    Err(error) => {
                        let text = error.to_string();
                        assert!(text.contains(expected), "{id}: {text:?} lacks {expected:?}");
                    }
                }
            }
            other => panic!("{id}: unknown expect {other:?}"),
        }
    }
    count
}

#[test]
fn r1_credential_shapes() {
    for kind in CREDENTIAL_KINDS {
        let name = format!("{kind}:holder");
        assert!(
            is_known_credential(&name),
            "{name} is not a known credential"
        );
    }
    for form in INVALID_FORMS {
        let name = format!("invalid:{form}");
        assert!(
            is_known_credential(&name),
            "{name} is not a known credential"
        );
    }
    for bare in BARE_CREDENTIALS {
        assert!(
            is_known_credential(bare),
            "{bare} is not a known credential"
        );
    }
    for bad in [
        "wizard:holder",
        "session:Holder",
        "session:",
        "invalid:unknown_form",
    ] {
        assert!(!is_known_credential(bad), "{bad} is accepted");
    }
    let parsed = parse_case(&case("pilot_probe_session", "session:holder", &[]));
    assert!(
        parsed.is_ok(),
        "a session credential is refused: {parsed:?}"
    );
    let refused = parse_case(&case("pilot_probe_bad", "wizard:holder", &[]));
    assert!(refused.is_err(), "an unknown credential kind is accepted");
}

#[test]
fn r2_target_key() {
    let backend = case(
        "pilot_probe_backend_status",
        "operator",
        &[("target", json!("backend"))],
    );
    let parsed = parse_case(&backend);
    assert!(parsed.is_ok(), "a backend target is refused: {parsed:?}");
    let sideways = case(
        "pilot_probe_x",
        "operator",
        &[("target", json!("sideways"))],
    );
    assert!(parse_case(&sideways).is_err(), "a bad target is accepted");
    assert!(
        check_pilot_keys(&sideways).is_err(),
        "the pilot check accepts a bad target"
    );
}

#[test]
fn r3_seed_kinds() {
    let seeds = json!([
        {"project": {"policy": {}}},
        {"principal": {"label": "caller", "kind": "session", "status": "active", "agent": "agent"}},
        {"git": "linear", "worktrees": [], "dirty": {}},
        {"team": {}}
    ]);
    let seeded = case("pilot_probe_seeded", "operator", &[]);
    let mut object = seeded.as_object().expect("case").clone();
    object.insert("seed".into(), seeds);
    let reordered = reorder_seed(object);
    let parsed = parse_case(&reordered);
    assert!(parsed.is_ok(), "a pilot seed kind is refused: {parsed:?}");
    let mut unknown = reordered.as_object().expect("case").clone();
    unknown.insert("seed".into(), json!([{"wizard": {}}]));
    assert!(
        parse_case(&Value::Object(unknown)).is_err(),
        "an unknown seed kind is accepted"
    );
}

/// A case seeded by one `http` step.
fn http_seeded(step: Value) -> Value {
    let seeded = case("pilot_probe_http_seeded", "operator", &[]);
    let mut object = seeded.as_object().expect("case").clone();
    object.insert("seed".into(), json!([{"http": step}]));
    reorder_seed(object)
}

#[test]
fn an_http_seed_step_may_expect_a_tool_failure_on_the_rest_tool_route() {
    let expecting = json!({
        "method": "POST",
        "path": "/api/mcp/synthetic-fixture/tools/fail_first",
        "credential": "none",
        "body": {"key": "synthetic-key"},
        "expect": "tool_failure"
    });
    let parsed = parse_case(&http_seeded(expecting.clone()));
    assert!(
        parsed.is_ok(),
        "a seed step that expects a tool failure is refused: {parsed:?}"
    );
    let mut other = expecting.clone();
    other["expect"] = json!("tool_success");
    let refused = parse_case(&http_seeded(other));
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.to_string().contains("expect")),
        "a seed step's expect value other than tool_failure is not refused: {refused:?}"
    );
    let mut off_route = expecting;
    off_route["path"] = json!("/api/comms/send");
    let refused = parse_case(&http_seeded(off_route));
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.to_string().contains("expect")),
        "an expected tool failure off the REST tool route is not refused: {refused:?}"
    );
}

/// Put `seed` after `request`, where the key order holds it.
fn reorder_seed(object: Map<String, Value>) -> Value {
    let mut ordered = Map::new();
    for (key, value) in &object {
        if key == "seed" {
            continue;
        }
        ordered.insert(key.clone(), value.clone());
        if key == "request" {
            ordered.insert("seed".into(), object["seed"].clone());
        }
    }
    Value::Object(ordered)
}

#[test]
fn r4_as_recorded_order() {
    let window = window_of(&vector_file());
    let entry = json!({"table": "tasks", "key": ["id"], "order": "as_recorded", "normalizers": {}});
    let after = [
        row(json!({"id": "b", "title": "second"})),
        row(json!({"id": "a", "title": "first"})),
    ];
    let delta = table_delta(&[], &after, &entry, &window).expect("delta");
    let ids: Vec<&str> = delta["added"]
        .as_array()
        .expect("added")
        .iter()
        .filter_map(|image| image["id"].as_str())
        .collect();
    assert_eq!(
        ids,
        ["b", "a"],
        "added rows are sorted by key under as_recorded"
    );
}

#[test]
fn r5_ts_rank_vectors() {
    assert_eq!(
        replay_vectors("ts_rank"),
        3,
        "the ts_rank vectors are not all present"
    );
}

#[test]
fn r6_seq_rank_vectors() {
    assert_eq!(
        replay_vectors("seq_rank"),
        3,
        "the seq_rank vectors are not all present"
    );
}

#[test]
fn r7_alias_vectors() {
    assert_eq!(
        replay_vectors("alias"),
        3,
        "the alias vectors are not all present"
    );
}

#[test]
fn r8_changed_only_form() {
    let window = window_of(&vector_file());
    let entry = json!({"table": "config_store", "key": ["key"], "order": "set", "normalizers": {}});
    let before = [row(json!({"key": "a.b", "value": "\"one\""}))];
    let after = [row(json!({"key": "a.b", "value": "\"two\""}))];
    let delta = table_delta(&before, &after, &entry, &window).expect("delta");
    assert_eq!(
        delta["changed"],
        json!([{"key": {"key": "a.b"}, "column": "value", "change": "changed"}]),
        "a denied column's change shows its values"
    );
    let added = table_delta(&[], &after, &entry, &window).expect("delta");
    assert_eq!(
        added["added"],
        json!([{"key": "a.b", "value": "@denied@"}]),
        "a denied column shows its value in an added image"
    );
}

#[test]
fn r9_pilot_vector_file_replays() {
    assert_eq!(replay_vectors(""), 9, "the pilot vector file has 9 vectors");
}

/// A CORS preflight answer with allowlisted, access-control-* and other headers.
const CORS_ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-type: text/plain; charset=utf-8\r\nAccess-Control-Max-Age: 600\r\naccess-control-allow-origin: http://localhost:5173\r\nAccess-Control-Allow-Methods: GET, OPTIONS\r\naccess-control-allow-credentials: true\r\nset-cookie: synthetic=1; Path=/\r\nvary: Origin\r\ncontent-length: 2\r\n\r\nOK";

#[test]
fn an_opted_in_case_keeps_its_access_control_headers_in_name_order() {
    // Golden (Python http_corpus.normalize_response with cors_headers): the allowlisted headers
    // first, then each access-control-* header by name; set-cookie and vary are absent.
    let (status, headers, body) =
        parse_response_for_case(CORS_ANSWER, true).expect("the response parses");
    assert_eq!(status, 200);
    let names: Vec<&str> = headers.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "content-type",
            "access-control-allow-credentials",
            "access-control-allow-methods",
            "access-control-allow-origin",
            "access-control-max-age",
        ],
        "an opted-in case does not keep exactly its allowlisted and access-control-* headers"
    );
    assert_eq!(
        headers["access-control-allow-origin"],
        json!("http://localhost:5173")
    );
    assert_eq!(body, json!("OK"));
}

#[test]
fn the_loader_accepts_a_case_that_opts_in_to_cors_headers() {
    let mut object = case("pilot_probe_cors", "none", &[])
        .as_object()
        .expect("case object")
        .clone();
    let mask = object.remove("mask").expect("mask");
    object.insert("cors_headers".into(), json!(true));
    object.insert("mask".into(), mask);
    let opted_in = Value::Object(object);
    let parsed = parse_case(&opted_in);
    assert!(
        parsed.is_ok(),
        "the loader refuses the cors_headers key: {parsed:?}"
    );
    let checked = check_pilot_keys(&opted_in);
    assert!(
        checked.is_ok(),
        "the pilot check refuses the cors_headers key: {checked:?}"
    );
}

#[test]
fn the_loader_refuses_a_cors_headers_value_other_than_true() {
    for value in [json!(false), json!("true"), json!(1), Value::Null] {
        let mut object = case("pilot_probe_cors", "none", &[])
            .as_object()
            .expect("case object")
            .clone();
        let mask = object.remove("mask").expect("mask");
        object.insert("cors_headers".into(), value.clone());
        object.insert("mask".into(), mask);
        let parsed = parse_case(&Value::Object(object));
        assert!(
            parsed.is_err(),
            "the loader accepts cors_headers {value}: {parsed:?}"
        );
    }
}

#[test]
fn a_case_without_the_key_keeps_only_its_allowlisted_headers() {
    let (_, headers, _) = parse_response_for_case(CORS_ANSWER, false).expect("the response parses");
    let names: Vec<&str> = headers.keys().map(String::as_str).collect();
    assert_eq!(names, ["content-type"]);
}
