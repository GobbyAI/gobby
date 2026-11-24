//! The pilot case format on the Rust side: credential shapes, the target key, seed kinds, the
//! `as_recorded` order, the rank and alias normalizers, and the changed-only form of a denied
//! column. The normalizer vectors are the shared file both engines replay.

use std::path::PathBuf;

use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::corpus::parse_case;
use super::corpus_pilot::multipart_body;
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

/// `case` with `side_effects` placed between `response` and `mask`, as the key order requires.
fn case_with_side_effects(name: &str, side_effects: Value) -> Value {
    let mut object = case(name, "none", &[])
        .as_object()
        .expect("case object")
        .clone();
    let mask = object.remove("mask").expect("mask");
    object.insert("side_effects".into(), side_effects);
    object.insert("mask".into(), mask);
    Value::Object(object)
}

#[test]
fn a_catalog_case_may_name_the_provider_loopback_channel() {
    // A loopback provider fake's request log is a case side effect (Python `corpus_v3.CHANNELS`).
    let listed = case_with_side_effects(
        "catalog_probe_loopback",
        json!([{"channel": "provider_loopback", "match": {"fakes": ["synthetic_llm"]}}]),
    );
    let refusal = parse_case(&listed).err().map(|error| error.to_string());
    assert!(
        refusal.is_none(),
        "the loader refused a provider_loopback side effect: {refusal:?}"
    );
    for (what, matched) in [
        ("no fakes", json!({})),
        ("an empty list", json!({"fakes": []})),
        ("a blank name", json!({"fakes": [""]})),
        ("a non-list", json!({"fakes": "synthetic_llm"})),
    ] {
        let unnamed = case_with_side_effects(
            "catalog_probe_loopback",
            json!([{"channel": "provider_loopback", "match": matched}]),
        );
        let refusal = parse_case(&unnamed).err().map(|error| error.to_string());
        assert!(
            refusal
                .as_deref()
                .is_some_and(|text| text.contains("fakes")),
            "{what} loads: {refusal:?}"
        );
    }
}

/// `case` whose request is a multipart POST built from `request` fields over a null body.
fn multipart_case(request: Value) -> Value {
    let mut object = case("catalog_probe_multipart", "none", &[])
        .as_object()
        .expect("case object")
        .clone();
    let mut sent = json!({"method": "POST", "path": "/api/auth/status", "query": {}, "headers": {}, "body": null});
    for (key, value) in request.as_object().expect("request fields") {
        sent[key] = value.clone();
    }
    object.insert("request".into(), sent);
    object.insert("ledger_key".into(), json!("HTTP POST /api/auth/status"));
    Value::Object(object)
}

fn synthetic_parts() -> Value {
    json!([
        {"name": "scope", "value": "project"},
        {"name": "file", "filename": "synthetic.zip", "content_type": "application/zip",
         "content_base64": "UEsDBHN5bnRoZXRpYw=="}
    ])
}

#[test]
fn the_loader_refuses_a_multipart_request_with_a_body_or_a_malformed_part() {
    let listed = multipart_case(json!({"multipart": synthetic_parts()}));
    let refusal = parse_case(&listed).err().map(|error| error.to_string());
    assert!(
        refusal.is_none(),
        "the loader refused a multipart request: {refusal:?}"
    );
    let file_part = synthetic_parts()[1].clone();
    let mut without_bytes = file_part.clone();
    without_bytes
        .as_object_mut()
        .expect("file part")
        .remove("content_base64");
    let mut not_base64 = file_part.clone();
    not_base64["content_base64"] = json!("not base64!");
    let mut extra = synthetic_parts()[0].clone();
    extra["extra"] = json!("x");
    for (what, request) in [
        (
            "a body beside the parts",
            json!({"body": {"name": "x"}, "multipart": synthetic_parts()}),
        ),
        ("no parts", json!({"multipart": []})),
        (
            "a part without a name",
            json!({"multipart": [{"value": "project"}]}),
        ),
        (
            "a file part without bytes",
            json!({"multipart": [without_bytes]}),
        ),
        (
            "bytes that are not base64",
            json!({"multipart": [not_base64]}),
        ),
        ("a part with an unknown key", json!({"multipart": [extra]})),
    ] {
        let refusal = parse_case(&multipart_case(request))
            .err()
            .map(|error| error.to_string());
        assert!(
            refusal
                .as_deref()
                .is_some_and(|text| text.contains("multipart")),
            "{what} loads: {refusal:?}"
        );
    }
}

#[test]
fn a_multipart_body_encodes_its_parts_in_order_under_one_boundary() {
    let parts = synthetic_parts();
    let (content_type, body) = multipart_body(parts.as_array().expect("parts"));
    assert_eq!(
        content_type,
        "multipart/form-data; boundary=gobby-corpus-multipart"
    );
    let expected = [
        &b"--gobby-corpus-multipart\r\nContent-Disposition: form-data; name=\"scope\"\r\n\r\nproject\r\n"[..],
        b"--gobby-corpus-multipart\r\nContent-Disposition: form-data; name=\"file\"; filename=\"synthetic.zip\"\r\nContent-Type: application/zip\r\n\r\nPK\x03\x04synthetic\r\n",
        b"--gobby-corpus-multipart--\r\n",
    ]
    .concat();
    assert_eq!(
        String::from_utf8_lossy(&body),
        String::from_utf8_lossy(&expected),
        "the multipart body differs"
    );
    let holding = json!([{"name": "note", "value": "--gobby-corpus-multipart"}]);
    let (content_type, _) = multipart_body(holding.as_array().expect("parts"));
    assert_eq!(
        content_type, "multipart/form-data; boundary=gobby-corpus-multipart-",
        "the boundary was not lengthened past a part that holds it"
    );
}

/// `case` with `seed` in its key-order place after `request`.
fn seeded_case(name: &str, seeds: Value) -> Value {
    let mut object = case(name, "operator", &[])
        .as_object()
        .expect("case object")
        .clone();
    object.insert("seed".into(), seeds);
    reorder_seed(object)
}

#[test]
fn a_catalog_case_may_seed_files_and_symlinks_with_mtimes() {
    // File and symlink seeds write into the case checkout (Python `recorder_v3_seeds.SEED_KINDS`).
    let seeds = json!([
        {"project": {}},
        {"file": {"path": "plans/real.md", "text": "synthetic\n", "mtime": "2026-01-02T03:04:05+00:00"}},
        {"symlink": {"path": "plans/link.md", "target": "real.md", "mtime": "2026-01-02T03:04:05+00:00"}}
    ]);
    let refusal = parse_case(&seeded_case("catalog_probe_files", seeds))
        .err()
        .map(|error| error.to_string());
    assert!(
        refusal.is_none(),
        "the loader refused file and symlink seeds: {refusal:?}"
    );
}

#[test]
fn a_catalog_git_step_may_stage_remove_push_to_an_origin_and_install_hooks() {
    // The git step's further keys (Python `corpus_v3.GIT_STEP_KEYS`).
    let seeds = json!([
        {"project": {}},
        {
            "git": "synthetic",
            "staged": {"c.txt": "c\n"},
            "removed": ["b.txt"],
            "origin": {"dir": "origins/synthetic", "push": {"trunk": "trunk"}, "hooks": {}},
            "hooks": {"pre-commit": "#!/bin/sh\nexit 1\n"}
        }
    ]);
    let refusal = parse_case(&seeded_case("catalog_probe_git_steps", seeds))
        .err()
        .map(|error| error.to_string());
    assert!(
        refusal.is_none(),
        "the loader refused the new git step keys: {refusal:?}"
    );
}

#[test]
fn a_catalog_case_may_name_the_git_delta_channel() {
    // A git_delta effect names the repositories it snapshots (Python `corpus_v3.CHANNELS`).
    let listed = case_with_side_effects(
        "catalog_probe_git_delta",
        json!([{"channel": "git_delta", "match": {"repos": ["checkout", "wt-side"]}}]),
    );
    let refusal = parse_case(&listed).err().map(|error| error.to_string());
    assert!(
        refusal.is_none(),
        "the loader refused a git_delta side effect: {refusal:?}"
    );
    for (what, matched) in [
        ("no repos", json!({})),
        ("an empty list", json!({"repos": []})),
        ("an absolute path", json!({"repos": ["/tmp/elsewhere"]})),
        ("an escaping path", json!({"repos": ["../elsewhere"]})),
        ("a non-list", json!({"repos": "checkout"})),
    ] {
        let unnamed = case_with_side_effects(
            "catalog_probe_git_delta",
            json!([{"channel": "git_delta", "match": matched}]),
        );
        let refusal = parse_case(&unnamed).err().map(|error| error.to_string());
        assert!(
            refusal
                .as_deref()
                .is_some_and(|text| text.contains("repos")),
            "{what} loads: {refusal:?}"
        );
    }
}
