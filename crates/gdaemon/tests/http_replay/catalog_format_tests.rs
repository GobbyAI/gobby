//! The catalog case format on the Rust side: the `provider_loopback` and `git_delta` side-effect
//! channels, a multipart request body and its encoding, `file` and `symlink` seeds, and the git
//! step's further keys. Each case is built from the pilot format tests' minimal HTTP case.

use serde_json::{Value, json};

use super::corpus::parse_case;
use super::corpus_pilot::multipart_body;
use super::pilot_format_tests::{case, reorder_seed};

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
