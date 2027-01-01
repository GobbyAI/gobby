use std::fs;
use std::path::PathBuf;

use gobby_daemon::node_commands::{CONTRACT_VERSION, round_trip_json};
use gobby_sessions::transcripts::{
    message_stats::compute_message_stats,
    observations::collect_observations,
    parser::{CliFormat, TranscriptParser},
    protocol::TranscriptRecord,
    render::render_transcript,
    search::search_messages,
    window::WindowResult,
};
use serde_json::{Value, json};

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

#[test]
fn transcript_commands_round_trip() {
    let corpus: Value =
        serde_json::from_str(include_str!("fixtures/node_commands/transcript.json"))
            .expect("transcript corpus");
    let cases = corpus["cases"].as_array().expect("transcript cases");
    let session = "fixture-run";
    let format = CliFormat::Claude;
    let mut parser = TranscriptParser::new(format, Some(session), None, chrono::Utc::now);
    let records = parser.parse_lines(&corpus["assistant_record"].to_string(), 0);
    let groups = render_transcript(format, session, &records);
    let matches = search_messages(format, session, &records, "fixture response", 1, false);
    let observations = collect_observations(Some(session), "claude", &records);
    let (message, usage) = records
        .iter()
        .find_map(|record| match record {
            TranscriptRecord::Message(message) => message.usage.map(|usage| (message, usage)),
            _ => None,
        })
        .expect("the provider's assistant response carries token usage");
    assert_eq!(groups.len(), 1);
    assert_eq!(matches.len(), 1);
    assert_eq!(observations.len(), 1);
    let window = WindowResult {
        groups,
        returned_count: 1,
        total_groups: 1,
        parsed_message_count: records.len(),
        degraded: false,
        degraded_reason: None,
    };
    let request_id = "c1111111-1111-4111-8111-111111111111";
    let mut commands = Vec::new();
    for case in cases {
        let name = field(case, "command");
        commands.push(name);
        let mut payload = corpus["transcript"]
            .as_object()
            .expect("transcript")
            .clone();
        payload.extend(case["query"].as_object().expect("command query").clone());
        let mut command = json!({
            "type": "command",
            "v": CONTRACT_VERSION,
            "request_id": request_id,
            "command": name,
            "payload": payload,
        });
        let result = match name {
            "transcript.window" => json!({"transcript_window": window}),
            "transcript.search" => {
                let mut result = case["result"].clone();
                result["transcript_matches"] = json!(matches);
                result
            }
            "transcript.process" => {
                let mut result = case["result"].clone();
                let page = &mut result["transcript_page"];
                page["message_stats"] = json!(compute_message_stats(format, &records));
                page["unmodeled_observations"] = json!(observations);
                page["token_events"] = json!([{
                    "message_id": message.message_id,
                    "source": "claude",
                    "origin": "transcript",
                    "model": message.model,
                    "input_tokens": usage.input_tokens,
                    "output_tokens": usage.output_tokens,
                    "cache_creation_tokens": usage.cache_creation_tokens,
                    "cache_read_tokens": usage.cache_read_tokens,
                    "event_at": message.timestamp,
                    "context_window": null,
                    "metadata": null,
                    "api_calls": null,
                }]);
                result
            }
            _ => case["result"].clone(),
        };
        let reply = json!({
            "type": "reply",
            "v": CONTRACT_VERSION,
            "request_id": request_id,
            "ok": true,
            "result": result,
        });
        for (kind, frame) in [("command", &command), ("reply", &reply)] {
            let encoded = round_trip_json(kind, &frame.to_string())
                .unwrap_or_else(|error| panic!("{name} {kind} rejected: {error}"));
            let decoded: Value = serde_json::from_str(&encoded).expect("encoded frame");
            assert_eq!(&decoded, frame, "{name} {kind}");
        }
        if name == "transcript.process" {
            let mut invalid = command.clone();
            invalid["payload"]
                .as_object_mut()
                .expect("processing payload")
                .remove("timeout_ms");
            assert!(
                round_trip_json("command", &invalid.to_string()).is_err(),
                "processing accepted a command without a timeout"
            );
            for timeout in case["invalid_timeouts_ms"]
                .as_array()
                .expect("invalid timeouts")
            {
                invalid["payload"]["timeout_ms"] = timeout.clone();
                assert!(
                    round_trip_json("command", &invalid.to_string()).is_err(),
                    "processing accepted timeout_ms={timeout}"
                );
            }
            let mut missing_model = reply.clone();
            missing_model["result"]["transcript_page"]["token_events"][0]
                .as_object_mut()
                .expect("token event")
                .remove("model");
            assert!(
                round_trip_json("reply", &missing_model.to_string()).is_err(),
                "processing accepted a token event without model"
            );
        }
        if name == "transcript.window" {
            let mut missing_reason = reply.clone();
            missing_reason["result"]["transcript_window"]
                .as_object_mut()
                .expect("transcript window")
                .remove("degraded_reason");
            assert!(
                round_trip_json("reply", &missing_reason.to_string()).is_err(),
                "window accepted a reply without degraded_reason"
            );
        }
        if name == "transcript.search" {
            let mut exhausted = reply.clone();
            exhausted["result"]["resume_group"] = Value::Null;
            let encoded = round_trip_json("reply", &exhausted.to_string())
                .expect("an exhausted owner has no resume group");
            assert_eq!(
                serde_json::from_str::<Value>(&encoded).expect("encoded exhausted reply"),
                exhausted
            );
        }
        if name == "transcript.status" {
            let mut no_archive = reply.clone();
            let status = &mut no_archive["result"]["transcript_status"];
            status["archive_exists"] = json!(false);
            status["compressed_size"] = Value::Null;
            status["archive_path"] = Value::Null;
            let encoded = round_trip_json("reply", &no_archive.to_string())
                .expect("a live-only transcript has no archive metadata");
            assert_eq!(
                serde_json::from_str::<Value>(&encoded).expect("encoded live-only status"),
                no_archive
            );
        }
        command["payload"]["machine_id"] = json!("11111111-1111-4111-8111-111111111111");
        assert!(
            round_trip_json("command", &command.to_string()).is_err(),
            "{name} accepted a payload-selected machine"
        );
        let payload = command["payload"].as_object_mut().expect("payload");
        payload.remove("machine_id");
        payload.remove("transcript_path");
        assert!(
            round_trip_json("command", &command.to_string()).is_err(),
            "{name} accepted a command without its required transcript path"
        );
    }
    assert_eq!(
        commands,
        [
            "transcript.read",
            "transcript.window",
            "transcript.search",
            "transcript.status",
            "transcript.restore",
            "transcript.compact_boundary",
            "transcript.process",
        ]
    );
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
    assert_eq!(CONTRACT_VERSION, 7);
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
