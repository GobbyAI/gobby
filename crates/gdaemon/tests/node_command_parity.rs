use std::fs;
use std::path::PathBuf;

use gobby_daemon::node_commands::{CONTRACT_VERSION, round_trip_json};

/// The version 3 commands and one reply per outcome.
const V3_MESSAGES: &[&str] = &[
    "command.workspace.merge",
    "command.workspace.remove",
    "command.checkout.status",
    "reply.workspace.merge.merged",
    "reply.workspace.merge.already_merged",
    "reply.workspace.merge.conflict",
    "reply.workspace.merge.target_dirty",
    "reply.workspace.merge.busy",
    "reply.workspace.remove.removed",
    "reply.workspace.remove.dirty",
    "reply.workspace.remove.unmerged",
    "reply.workspace.remove.busy",
    "reply.checkout.status",
    "reply.checkout.status.nulls",
];

/// The version 4 `checkout.read` command with both query forms, both replies and the three error replies.
const V4_MESSAGES: &[&str] = &[
    "command.checkout.read.files",
    "command.checkout.read.git",
    "reply.checkout.read.files",
    "reply.checkout.read.git",
    "reply.checkout.read.error.invalid_payload",
    "reply.checkout.read.error.no_project_root",
    "reply.checkout.read.error.outside",
];

fn corpus_list(key: &str) -> Vec<serde_json::Value> {
    read_corpus_list("corpus.json", key)
}

fn read_corpus_list(file: &str, key: &str) -> Vec<serde_json::Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/node_commands")
        .join(file);
    let text = fs::read_to_string(path).expect("corpus");
    let document: serde_json::Value = serde_json::from_str(&text).expect("corpus json");
    document[key].as_array().expect(key).clone()
}

fn field<'a>(message: &'a serde_json::Value, key: &str) -> &'a str {
    message[key].as_str().expect(key)
}

fn round_trip_mismatch(message: &serde_json::Value) -> Option<String> {
    let name = field(message, "name");
    let raw = field(message, "json");
    let value: serde_json::Value = serde_json::from_str(raw).expect("message json");
    if value["v"].as_u64() != Some(CONTRACT_VERSION) {
        return Some(format!("{name} has the wrong contract version"));
    }
    match round_trip_json(field(message, "kind"), raw) {
        Ok(encoded) if encoded == raw => None,
        Ok(encoded) => Some(format!("{name} encoded as `{encoded}`, expected `{raw}`")),
        Err(error) => Some(format!("{name} failed to decode: {error}")),
    }
}

fn assert_round_trips(names: &[&str]) -> usize {
    let messages = corpus_list("messages");
    let mut checked = 0;
    for &name in names {
        let message = messages
            .iter()
            .find(|message| field(message, "name") == name)
            .unwrap_or_else(|| panic!("corpus has no message {name}"));
        if let Some(mismatch) = round_trip_mismatch(message) {
            panic!("{mismatch}");
        }
        checked += 1;
    }
    checked
}

#[test]
fn v3_commands_round_trip() {
    assert_eq!(assert_round_trips(V3_MESSAGES), V3_MESSAGES.len());
}

#[test]
fn v4_checkout_read_round_trips() {
    assert_eq!(assert_round_trips(V4_MESSAGES), V4_MESSAGES.len());
}

/// The decode error for one invalid entry, or `None` when it names `expect`.
fn invalid_mismatch(message: &serde_json::Value, expect: &str) -> Option<String> {
    let name = field(message, "name");
    match round_trip_json(field(message, "kind"), field(message, "json")) {
        Ok(decoded) => Some(format!("{name} decoded as {decoded}")),
        Err(error) if error.to_string().contains(expect) => None,
        Err(error) => Some(format!("{name} error `{error}` lacks `{expect}`")),
    }
}

#[test]
fn workspace_bind_round_trips() {
    let messages = read_corpus_list("workspace_bind.json", "messages");
    assert_eq!(CONTRACT_VERSION, 5);
    assert_eq!(messages.len(), 8);
    let mismatches: Vec<_> = messages.iter().filter_map(round_trip_mismatch).collect();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn workspace_bind_refuses_invalid_payloads() {
    let invalid = read_corpus_list("workspace_bind.json", "invalid");
    assert_eq!(invalid.len(), 8);
    let mismatches: Vec<String> = invalid
        .iter()
        .filter_map(|message| invalid_mismatch(message, field(message, "expect")))
        .collect();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn named<'a>(entries: &'a [serde_json::Value], name: &str) -> &'a serde_json::Value {
    entries
        .iter()
        .find(|entry| field(entry, "name") == name)
        .expect(name)
}

#[test]
fn invalid_messages_fail() {
    let invalid = corpus_list("invalid");
    assert_eq!(invalid.len(), 35);
    let mismatches: Vec<String> = invalid
        .iter()
        .filter_map(|message| invalid_mismatch(message, field(&message["expect"], "rust")))
        .collect();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn invalid_expectation_detects_changed_cause() {
    let invalid = corpus_list("invalid");
    let omitted = named(&invalid, "invalid.omitted_nullable");
    let unknown = named(&invalid, "invalid.unknown_field");
    let expect = field(&omitted["expect"], "rust");
    assert!(invalid_mismatch(omitted, expect).is_none());
    let mut changed = omitted.clone();
    changed["kind"] = unknown["kind"].clone();
    changed["json"] = unknown["json"].clone();
    assert!(invalid_mismatch(&changed, expect).is_some());
}

fn full_report() -> serde_json::Value {
    let messages = corpus_list("messages");
    serde_json::from_str(field(named(&messages, "report.full"), "json"))
        .expect("report fixture JSON")
}

fn accepted_report_fingerprints(pointer: &str) -> Vec<String> {
    let mut report = full_report();
    [
        "g".repeat(64),
        "A".repeat(64),
        "a".repeat(63),
        "a".repeat(65),
    ]
    .into_iter()
    .filter(|fingerprint| {
        *report.pointer_mut(pointer).expect("fixture fingerprint") = fingerprint.clone().into();
        round_trip_json("report", &report.to_string()).is_ok()
    })
    .collect()
}

#[test]
fn report_rejects_invalid_attention_fingerprint() {
    let accepted = accepted_report_fingerprints("/agents/0/pane/attention/fingerprint");
    assert!(
        accepted.is_empty(),
        "accepted invalid fingerprints: {accepted:?}"
    );
}

#[test]
fn report_rejects_invalid_attention_payload_fingerprint() {
    let accepted = accepted_report_fingerprints("/agents/0/pane/attention/payload/fingerprint");
    assert!(
        accepted.is_empty(),
        "accepted invalid fingerprints: {accepted:?}"
    );
}

#[test]
fn report_enforces_pane_tail_character_limit() {
    let mut report = full_report();
    report["agents"][0]["pane"]["tail"] = "🦀".repeat(2_001).into();
    assert!(
        round_trip_json("report", &report.to_string()).is_err(),
        "accepted a pane tail longer than 2,000 characters"
    );
}

#[test]
fn report_round_trips_valid_fingerprints_and_full_length_unicode_tail() {
    let mut report = full_report();
    report["agents"][0]["pane"]["tail"] = "🦀".repeat(2_000).into();
    let encoded = round_trip_json("report", &report.to_string()).expect("valid report");
    let decoded: serde_json::Value = serde_json::from_str(&encoded).expect("round-trip JSON");
    assert_eq!(decoded, report);
}
