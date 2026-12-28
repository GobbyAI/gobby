use std::fmt;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use gobby_sessions::execution_chain::cell_shell_reach::may_reach_shell;
use gobby_sessions::execution_chain::chain::ExecutionChainCorrelator;
use gobby_sessions::execution_chain::literal_shell_calls::literal_shell_calls;
use gobby_sessions::execution_chain::native_exec_failures::NativeFailureReceipts;
use gobby_sessions::execution_chain::pending_execution::ExecutionState;
use gobby_sessions::execution_chain::rollout_prefix::{RolloutPrefix, TRANSCRIPT_READ_CHUNK_BYTES};
use gobby_sessions::transcripts::agy::read_current_user_prompt;
use gobby_sessions::transcripts::codex_items::{
    CommandExecutionOutcome, normalize_command_execution,
};
use gobby_sessions::transcripts::droid::{
    droid_transcript_confirms_turn_cancellation, droid_transcript_has_tool_id,
};
use gobby_sessions::transcripts::parser::{CliFormat, TranscriptParser};
use gobby_sessions::transcripts::protocol::TranscriptRecord;
use gobby_sessions::transcripts::tool_activity::{
    ToolActivityEntry, canonical_tool_name, codex_item_activity, commit_outcome,
    extract_result_metadata, format_tool_activity_line, render_tool_activity,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

const CORPUS: &str = "../../tests/contracts/sessions_transcripts";
const SESSION: &str = "synthetic-session"; // tests/contracts/sessions_transcripts_support.py:30

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(CORPUS)
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read oracle JSON")).expect("decode oracle JSON")
}

fn format_for(name: &str) -> CliFormat {
    match name {
        "claude" => CliFormat::Claude,
        "codex" => CliFormat::Codex,
        "droid" => CliFormat::Droid,
        "grok" => CliFormat::Grok,
        "agy" => CliFormat::Agy,
        other => panic!("unexpected oracle provider {other}"),
    }
}

fn fixed_clock() -> DateTime<Utc> {
    // tests/contracts/vector_clock.py:27
    DateTime::parse_from_rfc3339("2026-11-23T12:00:00+00:00")
        .unwrap()
        .to_utc()
}

fn parser(format: CliFormat, path: Option<&Path>) -> TranscriptParser {
    TranscriptParser::new(format, Some(SESSION), path, fixed_clock)
}

fn json_lines(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

struct TestDirectory(PathBuf);

#[cfg(unix)]
#[test]
fn a_linked_droid_settings_file_is_ignored() {
    let root = TestDirectory(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
    fs::create_dir(&root.0).unwrap();
    let path = root.0.join("session.jsonl");
    let settings = root.0.join("session.settings.json");
    let usage = json!({"tokenUsage": {
        "inputTokens": 90, "outputTokens": 8, "cacheReadTokens": 0,
        "thinkingTokens": 0, "cacheCreationTokens": 0,
    }});
    fs::write(&settings, usage.to_string()).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/sessions/transcripts/fixtures/droid/dbf95187-5fa4-43a0-b207-8c24f412baf7.jsonl");
    let text = fs::read_to_string(fixture).unwrap();
    let adjustments = || {
        let mut streaming = parser(CliFormat::Droid, Some(&path));
        streaming.parse_events(&text, 0);
        streaming.finalize().len()
    };
    assert_eq!(adjustments(), 1, "a regular settings file supplies usage");
    let target = root.0.join("elsewhere.json");
    fs::rename(&settings, &target).unwrap();
    std::os::unix::fs::symlink(&target, &settings).unwrap();
    assert_eq!(adjustments(), 0);
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn providers_match_recorded_vectors() {
    let root = corpus();
    let manifest = read_json(&root.join("manifest.json"));
    let vectors = read_json(&root.join("cases/parse.json"));
    let cases = vectors["cases"].as_array().expect("oracle cases");
    assert_eq!(cases.len(), 9);
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let (format, text, path) = match case["fixture"].as_str() {
            Some(fixture) => {
                let spec = &manifest["fixtures"][fixture];
                let path = root.join(spec["path"].as_str().unwrap());
                let text = fs::read_to_string(&path).expect("read transcript fixture");
                (spec["cli_format"].as_str().unwrap(), text, Some(path))
            }
            None => (
                case["cli_format"].as_str().unwrap(),
                case["text"].as_str().unwrap().to_owned(),
                None,
            ),
        };
        let records = parser(format_for(format), path.as_deref()).parse_lines(&text, 0);
        assert_eq!(
            serde_json::to_value(records).unwrap(),
            case["expect"]["records"],
            "{id}"
        );
    }

    let path = root.join("fixtures/codex-golden-path.jsonl");
    let text = fs::read_to_string(path).unwrap();
    let positioned = parser(CliFormat::Codex, None).parse_events(&text, 0);
    let line_offsets: Vec<_> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(index, _)| index + 1))
        .collect();
    // tests/sessions/transcripts/test_streaming_parser.py:201-213
    assert!(!positioned.is_empty());
    for event in &positioned {
        assert_eq!(
            event.byte_offset,
            Some(line_offsets[event.raw_line_no] as u64)
        );
        let Some(TranscriptRecord::Message(message)) = event.records.first() else {
            continue;
        };
        assert_eq!(message.index, event.parsed_index);
    }

    // tests/sessions/transcripts/test_droid_parser.py:206-244
    let root = TestDirectory(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
    fs::create_dir(&root.0).unwrap();
    let path = root.0.join("child-session.jsonl");
    let (parent, child) = ((90_000, 800, 800_000), (95_000, 900, 850_000));
    for (id, (input, output, cache_read)) in [("parent-session", parent), ("child-session", child)]
    {
        fs::write(
            root.0.join(format!("{id}.settings.json")),
            json!({"tokenUsage": {
                "inputTokens": input, "outputTokens": output, "cacheReadTokens": cache_read,
                "thinkingTokens": 0, "cacheCreationTokens": 0,
            }})
            .to_string(),
        )
        .unwrap();
    }
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/sessions/transcripts/fixtures/droid/dbf95187-5fa4-43a0-b207-8c24f412baf7.jsonl");
    let text = fs::read_to_string(fixture).unwrap();
    let (first, tail) = text.split_once('\n').unwrap();
    let mut start: Value = serde_json::from_str(first).unwrap();
    start["parent"] = json!("parent-session");
    let text = format!("{start}\n{tail}");
    let mut streaming = parser(CliFormat::Droid, Some(&path));
    streaming.parse_events(&text, 0);
    let adjustments = streaming.finalize();
    assert_eq!(adjustments.len(), 1);
    assert_eq!(adjustments[0].field, "usage");
    assert_eq!(
        adjustments[0].value,
        json!({
            "input_tokens": 5000, "output_tokens": 100, "cache_creation_tokens": 0,
            "cache_read_tokens": 50000,
        })
    );
    provider_usage();
    agy_restores_pending_calls();
}

fn provider_usage() {
    // tests/sessions/test_transcript_parsers.py:2264-2285
    let codex = json!({"timestamp":"2024-06-15T10:30:00Z","type":"event_msg","payload":{
        "type":"token_count","info":{"last_token_usage":{
            "input_tokens":26435,"cached_input_tokens":25984,"output_tokens":10,
            "reasoning_output_tokens":2
        },"model_context_window":258400}
    }});
    // tests/sessions/transcripts/test_grok_parser.py:111-148,200-217
    let grok = json!({"timestamp":1784250127,"method":"_x.ai/session/update","params":{
        "sessionId":"grok-session","_meta":{"eventId":"grok-session-216","agentTimestampMs":1784250127054_i64},
        "update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn","modelCalls":2,
            "prompt_id":"prompt-1","reasoningTokens":7,"modelUsage":{"grok-4":{"inputTokens":100}},
            "usage":{"inputTokens":100,"outputTokens":20,"cachedReadTokens":30,
                "cacheCreationTokens":10,"totalTokens":120,"reasoningTokens":7,"modelCalls":2}
        }
    }});
    // tests/sessions/test_transcript_parsers.py:3000-3067
    let claude = json!({"type":"assistant","uuid":"advisor-turn","timestamp":"2026-09-26T09:01:44.614Z",
        "message":{"id":"msg_011CfRn9","model":"claude-fable-5-1","content":[
            {"type":"server_tool_use","id":"srvtoolu_1","name":"advisor","input":{}},
            {"type":"text","text":"Done."}
        ],"usage":{"input_tokens":34,"cache_creation_input_tokens":3477,
            "cache_read_input_tokens":336650,"output_tokens":2086,"iterations":[{
                "type":"message","input_tokens":2,"output_tokens":1982,
                "cache_read_input_tokens":169595,"cache_creation_input_tokens":937
            }]
        }}
    });
    for (format, record, (input, output, creation, read), content_type) in [
        (CliFormat::Codex, codex, (451, 10, 0, 25984), Some("usage")),
        (
            CliFormat::Grok,
            grok,
            (60, 20, 10, 30),
            Some("turn_completed"),
        ),
        (CliFormat::Claude, claude, (34, 2086, 3477, 336650), None),
    ] {
        // Python's expanded parser attaches the same usage to both Claude blocks.
        let expected_count = if matches!(format, CliFormat::Claude) {
            2
        } else {
            1
        };
        let records = parser(format, None).parse_lines(&json_lines(&[record]), 0);
        let usage: Vec<_> = records
            .iter()
            .filter_map(|record| {
                let TranscriptRecord::Message(message) = record else {
                    return None;
                };
                message.usage.as_ref().map(|usage| (message, usage))
            })
            .collect();
        assert_eq!(usage.len(), expected_count);
        for (message, usage) in usage {
            assert_eq!(
                (
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cache_creation_tokens,
                    usage.cache_read_tokens
                ),
                (input, output, creation, read),
            );
            if let Some(content_type) = content_type {
                assert_eq!(message.content_type, content_type);
            } else {
                assert_eq!(message.message_id.as_deref(), Some("msg_011CfRn9"));
                assert_eq!(message.context_used_tokens, None);
            }
        }
    }
}

fn agy_restores_pending_calls() {
    // tests/sessions/test_agy_transcript_parser.py:84-141,453-482
    let mut live = parser(CliFormat::Agy, None);
    let launch = json!({"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE",
        "created_at":"2026-08-22T08:21:24Z","tool_calls":[
            {"name":"run_command","args":{"CommandLine":"uv run pytest tests/a.py","Cwd":"/workspace","WaitMsBeforeAsync":2000}},
            {"name":"list_dir","args":{"DirectoryPath":"."}}
        ]
    });
    let before = live.parse_lines(&json_lines(&[launch]), 0);
    let mut restored = parser(CliFormat::Agy, None);
    restored.hydrate_state(&live.snapshot_state());
    let after = restored.parse_lines(&json_lines(&[
        json!({"step_index":5,"source":"MODEL","type":"GENERIC","status":"DONE",
            "created_at":"2026-08-22T08:21:24Z","content":"The command exited with code 7.\nOutput:\nboom\n"}),
        json!({"step_index":6,"source":"MODEL","type":"GENERIC","status":"DONE",
            "created_at":"2026-08-22T08:21:24Z","content":"entries"}),
    ]), 1);
    let begins = phase_events(&before, "begin");
    let ends = phase_events(&after, "end");
    assert_eq!((begins.len(), ends.len()), (2, 2));
    assert_eq!(
        (&ends[0].call_id, &ends[1].call_id),
        (&begins[0].call_id, &begins[1].call_id)
    );
    assert_eq!(
        ends[0].result.as_ref().map(|result| &result["exit_code"]),
        Some(&json!(7))
    );
    assert_eq!(ends[1].tool.as_deref(), Some("Ls"));
}

fn phase_events<'a>(
    records: &'a [TranscriptRecord],
    phase: &str,
) -> Vec<&'a gobby_sessions::transcripts::protocol::ParsedToolEvent> {
    records
        .iter()
        .filter_map(|record| match record {
            TranscriptRecord::ToolEvent(event) if event.phase == phase => Some(event),
            _ => None,
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct Diagnostic {
    target: String,
    level: Level,
    message: String,
}

#[derive(Clone, Default)]
struct Diagnostics(Arc<Mutex<Vec<Diagnostic>>>);

#[derive(Default)]
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0 = value.to_owned();
        }
    }
}

impl Subscriber for Diagnostics {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target().starts_with("gobby.parser_error.")
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut message = Message::default();
        event.record(&mut message);
        self.0.lock().unwrap().push(Diagnostic {
            target: event.metadata().target().to_owned(),
            level: *event.metadata().level(),
            message: message.0,
        });
    }
}

#[test]
fn decode_and_diagnostics_match_python() {
    let vectors = read_json(&corpus().join("cases/parse.json"));
    let cases = vectors["cases"].as_array().unwrap();
    for (provider, case) in ["claude", "codex", "droid", "grok", "agy"]
        .into_iter()
        .zip(cases)
    {
        let first = &case["expect"]["records"][0];
        let raw = first["raw_json"].to_string();
        let original = first["content"].as_str().unwrap();
        // tests/contracts/sessions_transcripts/cases/parse.json, edge_unicode_line_separators.
        let separated = "line one\u{2028}line two\u{2029}paragraph\u{85}next";
        let unicode = raw.replace(original, separated);
        let input = format!("junk\n{raw}\n{{\"part\":\"\n{raw}\n[]\n{raw}\n{unicode}\n{raw}\n\n");

        let capture = Diagnostics::default();
        let records = tracing::subscriber::with_default(capture.clone(), || {
            parser(format_for(provider), None).parse_lines(&input, 0)
        });
        let contents: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                TranscriptRecord::Message(message) => message.content.as_str(),
                TranscriptRecord::ToolEvent(_) | TranscriptRecord::GroupEnd => None,
            })
            .collect();

        let expected: &[&str] = if provider == "agy" {
            &[
                original, "", original, "", original, "", separated, "", original,
            ]
        } else {
            &[original, original, original, separated, original]
        };
        assert_eq!(contents.as_slice(), expected, "{provider}");
        let (second, third) = match provider {
            "agy" => (2, 5),
            "grok" => (2, 4),
            _ => (1, 2),
        };
        // Oracle probe: exact CPython decoder details and each provider's index convention.
        assert_diagnostics(
            &capture,
            provider,
            &[
                (
                    Level::DEBUG,
                    0,
                    "non_json): Expecting value: line 1 column 1 (char 0) (5 bytes)",
                ),
                (
                    Level::DEBUG,
                    second,
                    "non_json): Invalid control character at: line 1 column 10 (char 9) (10 bytes)",
                ),
                (
                    Level::DEBUG,
                    third,
                    "non_json): Line is not a JSON object (3 bytes)",
                ),
            ],
        );

        let mut parser = parser(format_for(provider), None);
        for (case_index, (bad_line, level, detail)) in [
            (
                "{\"a\":\n",
                Level::INFO,
                "truncated): Expecting value: line 2 column 1 (char 6)",
            ),
            (
                "{\"a\":1\n",
                Level::INFO,
                "truncated): Expecting ',' delimiter: line 2 column 1 (char 7)",
            ),
            (
                "{bad}\n",
                Level::DEBUG,
                "non_json): Expecting property name enclosed in double quotes: line 1 column 2 (char 1)",
            ),
            (
                "{\"a\":\"",
                Level::INFO,
                "truncated): Unterminated string starting at: line 1 column 6 (char 5)",
            ),
            (
                "{\"bad\": \"synthetic-private-é\"",
                Level::INFO,
                "truncated): Expecting ',' delimiter: line 1 column 30 (char 29)",
            ),
        ].into_iter().enumerate() {
            let capture = Diagnostics::default();
            tracing::subscriber::with_default(capture.clone(), || {
                parser.parse_lines(&format!("{raw}\n{bad_line}"), 0)
            });
            let body = format!("{detail} ({} bytes)", bad_line.len());
            let line = if provider == "agy" && case_index > 0 { 2 } else { 1 };
            assert_diagnostics(&capture, provider, &[(level, line, &body)]);
        }
    }
}

fn assert_diagnostics(capture: &Diagnostics, provider: &str, expected: &[(Level, usize, &str)]) {
    let diagnostics = capture.0.lock().unwrap();
    assert_eq!(
        diagnostics.len(),
        expected.len(),
        "{provider}: {diagnostics:?}"
    );
    for (diagnostic, (level, line, detail)) in diagnostics.iter().zip(expected) {
        assert_eq!(diagnostic.target, format!("gobby.parser_error.{provider}"));
        assert_eq!(diagnostic.level, *level);
        assert!(!diagnostic.message.contains("synthetic-private"));
        let (_, message) = diagnostic
            .message
            .split_once("] ")
            .expect("diagnostic timestamp");
        assert_eq!(
            message,
            format!("line:{line} session:{SESSION} — Malformed line ({detail}")
        );
    }
}

#[test]
fn a_claude_api_request_record_leaves_no_trace() {
    assert_eq!(claude_record_diagnostics("api-request"), []);
}

#[test]
fn a_claude_call_started_record_leaves_no_trace() {
    assert_eq!(claude_record_diagnostics("call-started"), []);
}

fn claude_record_diagnostics(kind: &str) -> Vec<Diagnostic> {
    let input = json_lines(&[
        json!({"type": kind, "note": "made-up content"}),
        json!({"type": "user", "message": {"role": "user", "content": "made-up prompt"}}),
    ]);
    let capture = Diagnostics::default();
    let records = tracing::subscriber::with_default(capture.clone(), || {
        parser(CliFormat::Claude, None).parse_lines(&input, 0)
    });
    let contents: Vec<_> = records
        .iter()
        .map(|record| match record {
            TranscriptRecord::Message(message) => message.content.as_str(),
            TranscriptRecord::ToolEvent(_) | TranscriptRecord::GroupEnd => None,
        })
        .collect();
    assert_eq!(contents, [Some("made-up prompt")]);
    std::mem::take(&mut *capture.0.lock().unwrap())
}

#[test]
fn unknown_records_are_logged_without_their_contents() {
    for (provider, record, expected) in [
        (
            "claude",
            json!({
                "z": null, "type": "weird", "data": {"nested": "synthetic-private"}, "a\nkey": 1
            }),
            r#"weird keys:["a\nkey", "data", "type", "z"]"#,
        ),
        (
            "claude",
            json!({"type": {"note": "synthetic-private"}}),
            r#"<missing> keys:["type"]"#,
        ),
        ("claude", json!({}), "<missing> keys:[]"),
        (
            "claude",
            json!({"type": "future\nrecord", "é": 1}),
            r#"future\nrecord keys:["type", "\u00e9"]"#,
        ),
        (
            "agy",
            json!({
                "source": "SYNTHETIC", "type": "RECORD", "note": "synthetic-private",
                "timestamp": "2020-01-01T00:00:00Z"
            }),
            r#"SYNTHETIC/RECORD keys:["note", "source", "timestamp", "type"]"#,
        ),
    ] {
        let capture = Diagnostics::default();
        let records = tracing::subscriber::with_default(capture.clone(), || {
            parser(format_for(provider), None).parse_lines(&json_lines(&[record]), 0)
        });
        assert_eq!(records.len(), 1, "{expected}");
        let diagnostics = capture.0.lock().unwrap();
        assert_eq!(diagnostics.len(), 1, "{expected}: {diagnostics:?}");
        let message = &diagnostics[0].message;
        assert!(!message.contains("synthetic-private"));
        assert_eq!(
            message,
            &format!(
                "[2026-11-23T12:00:00+00:00] line:0 session:{SESSION} — Unknown block type: {expected}"
            )
        );
    }
}

fn codex_item(payload: Value) -> Value {
    // tests/sessions/test_codex_nested_exec_outcomes.py:22-29
    json!({"timestamp": "2026-07-18T21:00:00Z", "type": "response_item", "payload": payload})
}

fn codex_call(id: &str, name: &str, input: &str) -> Value {
    // tests/sessions/test_codex_nested_exec_outcomes.py:32-40
    codex_item(json!({"type": "custom_tool_call", "call_id": id, "name": name, "input": input}))
}

fn codex_output(id: &str, texts: &[&str]) -> Value {
    // tests/sessions/test_codex_nested_exec_outcomes.py:43-50
    let output: Vec<_> = texts
        .iter()
        .map(|text| json!({"type": "input_text", "text": text}))
        .collect();
    codex_item(json!({"type": "custom_tool_call_output", "call_id": id, "output": output}))
}

#[test]
fn codex_execution_outcomes_use_the_result_line_timestamp() {
    let completed = json!({
        "timestamp": "2026-07-18T21:00:01Z",
        "type": "event_msg",
        "payload": {
            "type": "item_completed",
            "item": {"type": "CommandExecution", "id": "completed", "command": ["pwd"],
                     "exit_code": 0, "stdout": "/fixture"},
        },
    });
    let input = r#"const result = await tools.exec_command({cmd:"pwd"}); text(result);"#;
    let mut resolved = codex_output("resolved", &[r#"{"exit_code":0,"output":"/fixture"}"#]);
    resolved["timestamp"] = json!("2026-07-18T21:00:02.5Z");
    let mut unknown = codex_output("unknown", &["Result unavailable"]);
    unknown["timestamp"] = Value::Null;
    let records = [
        completed,
        codex_call("resolved", "functions.exec", input),
        resolved,
        codex_call("unknown", "functions.exec", input),
        unknown,
    ];
    let outcomes: Vec<_> = parser(CliFormat::Codex, None)
        .parse_events(&json_lines(&records), 0)
        .into_iter()
        .flat_map(|event| event.codex_exec_outcomes)
        .collect();
    let timestamps: Vec<_> = outcomes
        .iter()
        .map(|outcome| (outcome.identity.as_str(), outcome.timestamp.as_str()))
        .collect();
    assert_eq!(
        timestamps,
        [
            ("completed:0", "2026-07-18T21:00:01+00:00"),
            ("resolved:0", "2026-07-18T21:00:02.500000+00:00"),
            ("unknown:0", "2026-11-23T12:00:00+00:00"),
        ],
    );
    assert_eq!(outcomes[2].result.get("success"), Some(&Value::Null));
}

fn evidence(parser: &mut TranscriptParser, input: &[Value]) -> Vec<(String, String, Option<i64>)> {
    parser
        .parse_events(&json_lines(input), 0)
        .into_iter()
        .flat_map(|event| event.codex_exec_outcomes)
        .map(|outcome| {
            (
                outcome.identity,
                outcome.command,
                outcome.result.get("exit_code").and_then(Value::as_i64),
            )
        })
        .collect()
}

#[test]
fn codex_evidence_is_attributed_once() {
    let mut codex = parser(CliFormat::Codex, None);
    // tests/sessions/test_codex_nested_exec_outcomes.py:81-96
    let real = [
        codex_call(
            "exec-1",
            "exec",
            r#"const r = await tools.exec_command({cmd:"uv run ruff check src/gobby"}); text(r);"#,
        ),
        codex_output(
            "exec-1",
            &[r#"{"exit_code":0,"output":"All checks passed"}"#],
        ),
    ];
    assert_eq!(
        evidence(&mut codex, &real),
        [(
            "exec-1:0".into(),
            "uv run ruff check src/gobby".into(),
            Some(0)
        )]
    );
    assert!(
        evidence(&mut codex, &real[1..]).is_empty(),
        "replayed output"
    );

    // tests/sessions/test_codex_nested_exec_outcomes.py:211-237
    let launch = codex_call(
        "exec-restart",
        "exec",
        r#"const r = await tools.exec_command({cmd:"mypy src"}); text(r);"#,
    );
    let pending = [
        launch.clone(),
        codex_output("exec-restart", &["Script running with cell ID 53"]),
    ];
    assert!(evidence(&mut codex, &pending).is_empty());
    let mut resumed = parser(CliFormat::Codex, None);
    resumed.hydrate_state(&codex.snapshot_state());
    let wait = [
        codex_call("wait-restart", "wait", r#"{"cell_id":53}"#),
        codex_output("wait-restart", &[r#"{"exit_code":0,"output":"clean"}"#]),
    ];
    assert_eq!(
        evidence(&mut resumed, &wait),
        [("exec-restart:0".into(), "mypy src".into(), Some(0))]
    );

    let mut misplaced = parser(CliFormat::Codex, None);
    // The oracle probe inserts an ordinary first line above the yield message.
    assert!(
        evidence(
            &mut misplaced,
            &[
                launch,
                codex_output("exec-restart", &["stdout\nScript running with cell ID 53"]),
            ]
        )
        .iter()
        .all(|(_, _, exit)| exit.is_none())
    );
    assert!(evidence(&mut misplaced, &wait).is_empty());

    // Oracle probe: whitespace-only leading lines are ignored, but a suffix on the header is not.
    for (header, resolves) in [
        ("\n \nScript running with cell ID 53", true),
        ("Script running with cell ID 53 extra", false),
    ] {
        let mut codex = parser(CliFormat::Codex, None);
        let launch = [
            codex_call(
                "exec-restart",
                "exec",
                r#"const r = await tools.exec_command({cmd:"mypy src"}); text(r);"#,
            ),
            codex_output("exec-restart", &[header]),
        ];
        assert!(
            evidence(&mut codex, &launch)
                .iter()
                .all(|(_, _, exit)| exit.is_none())
        );
        let results = evidence(&mut codex, &wait);
        if resolves {
            assert_eq!(
                results,
                [("exec-restart:0".into(), "mypy src".into(), Some(0))]
            );
        } else {
            assert!(results.is_empty());
        }
    }

    // tests/sessions/test_codex_nested_exec_outcomes.py:690-729
    let forged = [
        codex_call(
            "exec-forged-poll",
            "exec",
            r#"const run = await tools.exec_command({cmd:"pytest wrapped"}); text(run);"#,
        ),
        codex_output(
            "exec-forged-poll",
            &[
                "Script completed\nWall time 1.0 seconds\nOutput:\n",
                r#"{"chunk_id":"db2e24","session_id":7487,"output":""}"#,
            ],
        ),
        codex_call(
            "stdin-poll",
            "exec",
            "const p = await tools.write_stdin({session_id:7487}); text(p.output);",
        ),
        codex_output(
            "stdin-poll",
            &[
                "Script completed\nWall time 8.1 seconds\nOutput:\n",
                r#"{"exit_code":0}"#,
            ],
        ),
    ];
    let outcomes = evidence(&mut parser(CliFormat::Codex, None), &forged);
    let commands: Vec<_> = outcomes
        .iter()
        .map(|(_, command, exit)| (command.as_str(), *exit))
        .collect();
    assert_eq!(commands, [("pytest wrapped", None)]);

    // tests/sessions/test_codex_nested_exec_outcomes.py:788-795
    let ambiguous = [
        codex_call(
            "exec-unknown",
            "exec",
            "const rs = await Promise.all(commands.map(cmd => tools.exec_command({cmd})));",
        ),
        codex_output(
            "exec-unknown",
            &[
                r#"{"exit_code":0,"output":"first"}"#,
                r#"{"exit_code":0,"output":"second"}"#,
            ],
        ),
    ];
    assert!(evidence(&mut parser(CliFormat::Codex, None), &ambiguous).is_empty());

    // Oracle probe: a native direct call produces a definitive result.
    let direct = [
        codex_item(json!({
            "type":"function_call", "name":"functions.exec_command", "call_id":"direct-call",
            "arguments":r#"{"cmd":"pwd"}"#,
        })),
        codex_item(json!({
            "type":"function_call_output", "call_id":"direct-call",
            "output":"Chunk ID: done\nWall time: 28.300 seconds\nProcess exited with code 0\nOriginal token count: 3\nFinal output:\ndone\n",
        })),
    ];
    assert_eq!(
        evidence(&mut parser(CliFormat::Codex, None), &direct),
        [("direct-call:0".into(), "pwd".into(), Some(0))]
    );

    // Oracle probe: a completed native add preserves the full file in both phases.
    let write = json!({
        "type":"event_msg", "timestamp":"2026-07-18T21:00:00Z",
        "payload":{"type":"item_completed","item":{
            "type":"FileChange","id":"add-1","status":"completed",
            "changes":{"src/item.py":{"type":"add","content":"answer = 42\n"}},
        }},
    });
    let events = parser(CliFormat::Codex, None).parse_events(&json_lines(&[write]), 0);
    let changes: Vec<_> = events
        .iter()
        .flat_map(|event| &event.records)
        .filter_map(|record| match record {
            TranscriptRecord::ToolEvent(event) => Some((
                event.phase.as_str(),
                event.call_id.as_deref(),
                event.arguments["content"].as_str(),
            )),
            TranscriptRecord::Message(_) | TranscriptRecord::GroupEnd => None,
        })
        .collect();
    assert_eq!(
        changes,
        [
            (
                "begin",
                Some("codex-file-add:add-1:src/item.py"),
                Some("answer = 42\n")
            ),
            (
                "end",
                Some("codex-file-add:add-1:src/item.py"),
                Some("answer = 42\n")
            ),
        ]
    );

    // tests/adapters/test_codex_typed_latch_sole_writer.py:15-36,56-63
    let mut chain = ExecutionChainCorrelator::default();
    assert!(chain.register_call("launch", "exec", &json!(
        r#"const r = await tools.exec_command({cmd:"pytest",workdir:"/w",tty:true,yield_time_ms:1000}); text(r);"#
    )));
    let resolution = chain.resolve_output(
        "launch",
        &json!("Script running with cell ID cell-y\nWall time 31.2 seconds\nOutput:\n"),
    );
    assert_eq!(resolution.state, ExecutionState::Pending);
    assert!(resolution.results.is_empty());
    chain.register_call(
        "typed",
        "exec",
        &json!(r#"text(await tools.write_stdin({session_id:5,chars:"ls\n"}));"#),
    );
    chain.abandon_unresolved_calls();
    assert!(chain.snapshot_state()["cells"].get("cell-y").is_some());
    assert_eq!(
        chain.snapshot_state()["sticky_unattributed"],
        json!(["launch"])
    );
    literal_and_shell_reach();
    native_failure_receipts();
    pty_outcomes();
}

fn literal_and_shell_reach() {
    // tests/hooks/test_codex_literal_cell_shape_cwd_proof.py:27,66-70,184-221
    let command = "uv run --no-sync pytest tests/hooks/test_codex_orphan_cell_cwd_proof.py -q";
    let launch = format!(
        "text(await tools.exec_command({{cmd:{command:?},workdir:\"/task\",yield_time_ms:1000,max_output_tokens:1800}}));"
    );
    let unbraced = json!(format!(
        "for (const t of [1, 2]) await tools.noop(), {launch}"
    ));
    assert!(literal_shell_calls(&unbraced).is_none());
    let poll = r#"text(await tools.write_stdin({chars:"",yield_time_ms:f()}));"#;
    assert!(may_reach_shell(&json!(poll)));
    // Oracle probe: a cell with only an ordinary output call cannot reach the shell.
    assert!(!may_reach_shell(&json!("text(1);")));
    assert!(literal_shell_calls(&json!(format!("{launch}{poll}"))).is_none());
    let identifier = json!(format!(
        "let elsewhere; for (const t of [1, 2]) await tools.noop(); elsewhere = {launch}"
    ));
    let calls = literal_shell_calls(&identifier);
    assert_eq!(
        calls.map(|calls| calls
            .into_iter()
            .map(|call| call["cmd"].clone())
            .collect::<Vec<_>>()),
        Some(vec![json!(command)]),
    );
}

fn native_failure_receipts() {
    // tests/mcp_proxy/tools/tasks/test_native_exec_abandonment.py:265-290
    let receipt = |call_id| {
        codex_output(
            call_id,
            &[
                "Script failed\nWall time 0.1 seconds\nOutput:\n",
                "Script error:\nexec_command failed: CreateProcess",
            ],
        )
    };
    let mut reader = NativeFailureReceipts::default();
    let original = json_lines(&[receipt("one"), receipt("two")]);
    let one = ["one".to_owned()].into_iter().collect();
    let two = ["two".to_owned()].into_iter().collect();
    let both = ["one".to_owned(), "two".to_owned()].into_iter().collect();
    assert_eq!(
        reader.failed_native_outer_calls(&mut Cursor::new(&original), &one),
        one
    );
    assert_eq!(
        reader.failed_native_outer_calls(&mut Cursor::new(&original), &both),
        both
    );
    let unfinished = format!("{original}{}", receipt("one"));
    assert!(
        reader
            .failed_native_outer_calls(&mut Cursor::new(&unfinished), &both)
            .is_empty()
    );
    assert_eq!(
        reader.failed_native_outer_calls(&mut Cursor::new(format!("{unfinished}\n")), &both),
        two
    );
    let rewritten = json_lines(&[receipt("one"), receipt("one"), receipt("one")]);
    assert!(
        reader
            .failed_native_outer_calls(&mut Cursor::new(rewritten), &both)
            .is_empty()
    );
}

fn pty_outcomes() {
    // tests/sessions/test_codex_nested_exec_outcomes.py:521-560
    let poll = |id: &str, name: &str, output: &str| {
        [
            codex_item(json!({"type":"function_call","call_id":id,"name":name,
            "arguments":r#"{"session_id":91,"chars":""}"#})),
            codex_item(json!({"type":"function_call_output","call_id":id,"output":output})),
        ]
    };
    let mut calls = vec![
        codex_call(
            "exec-direct-stdin",
            "functions.exec",
            r#"const r = await tools.exec_command({cmd:"pytest direct",tty:true}); text(r);"#,
        ),
        codex_output(
            "exec-direct-stdin",
            &[r#"{"session_id":91,"output":"still running"}"#],
        ),
    ];
    calls.extend(poll(
        "stdin-poll-1",
        "write_stdin",
        r#"{"session_id":91,"output":"still running"}"#,
    ));
    calls.extend(poll(
        "stdin-poll-2",
        "functions.write_stdin",
        r#"{"exit_code":7,"output":"one failed"}"#,
    ));
    assert_eq!(
        evidence(&mut parser(CliFormat::Codex, None), &calls),
        [(
            "exec-direct-stdin:0".into(),
            "pytest direct".into(),
            Some(7)
        )]
    );

    // tests/sessions/test_codex_nested_exec_outcomes.py:420-489
    for (command, first, suffix, success) in [
        (
            "uv run rtk pytest tests/terminals/test_pane_io.py",
            "Pytest: 58 passed\n",
            None,
            true,
        ),
        (
            "uv run rtk pytest tests/a.py",
            "Pytest: 1 passed",
            Some(", 1 failed\n"),
            false,
        ),
    ] {
        let type_command = format!(
            "const r = await tools.write_stdin({{session_id:901,chars:{:?}}}); text(JSON.stringify(r));",
            format!("{command}\n"),
        );
        let first_result = json!({"session_id":901,"output":first}).to_string();
        let calls = [
            codex_call(
                "shell",
                "exec",
                r#"const r = await tools.exec_command({cmd:"zsh",tty:true}); text(r);"#,
            ),
            codex_output("shell", &[r#"{"session_id":901,"output":"ready"}"#]),
            codex_call("first-chunk", "exec", &type_command),
            codex_output("first-chunk", &[&first_result]),
        ];
        let mut codex = parser(CliFormat::Codex, None);
        let mut outcomes = summary_evidence(&mut codex, &calls);
        if let Some(suffix) = suffix {
            assert!(outcomes.is_empty());
            let second_result = json!({"session_id":901,"output":suffix}).to_string();
            outcomes = summary_evidence(
                &mut codex,
                &[
                    codex_call(
                        "second-chunk",
                        "exec",
                        r#"const r = await tools.write_stdin({session_id:901,chars:""}); text(JSON.stringify(r));"#,
                    ),
                    codex_output("second-chunk", &[&second_result]),
                ],
            );
        }
        assert_eq!(outcomes, [(command.to_owned(), Some(success))]);
    }
}

fn summary_evidence(parser: &mut TranscriptParser, input: &[Value]) -> Vec<(String, Option<bool>)> {
    parser
        .parse_events(&json_lines(input), 0)
        .into_iter()
        .flat_map(|event| event.codex_exec_outcomes)
        .map(|outcome| {
            (
                outcome.command,
                outcome.result.get("success").and_then(Value::as_bool),
            )
        })
        .collect()
}

fn activity(tool_name: &str, tool_input: Value, error: Option<&str>) -> ToolActivityEntry {
    ToolActivityEntry {
        tool_name: tool_name.to_owned(),
        tool_input: tool_input.as_object().unwrap().clone(),
        error: error.map(str::to_owned),
        resolved: true,
        record_index: None,
    }
}

#[test]
fn tool_activity_matches_python() {
    // tests/sessions/transcripts/test_tool_activity.py:112-119,147-155
    let input = json!({"command": "git status"});
    let (name, arguments) = canonical_tool_name(Some("run_terminal_command"), &input);
    assert_eq!((name.as_str(), Value::Object(arguments)), ("Bash", input));
    let (name, arguments) = canonical_tool_name(
        Some("mcp__gobby__call_tool"),
        &json!({"arguments": "{not-json"}),
    );
    assert_eq!(
        (name.as_str(), Value::Object(arguments)),
        ("mcp__gobby__call_tool", json!({}))
    );

    // tests/sessions/test_transcript_renderer.py:559-589
    let result = json!({"exit_code": 0, "stdout": "line1\nline2", "stderr": "error1"});
    let metadata = extract_result_metadata("bash", &result, None);
    assert_eq!(
        Value::Object(metadata),
        json!({"exit_code": 0, "stdout_lines": 2, "stderr_lines": 1})
    );
    assert!(extract_result_metadata("unknown", &json!("something"), None).is_empty());

    // tests/sessions/transcripts/test_tool_activity.py:55-109
    let items = [
        json!({"payload":{"type":"message","role":"user","content":[]}}),
        json!({"payload":{"type":"item_completed","item":{
            "type":"McpToolCall","server":"gobby","tool":"call_tool",
            "arguments":{"server_name":"gobby-tasks","tool_name":"close_task","arguments":{"task_id":"#20728"}},
            "status":"completed","result":{"success":false,"error":"validation failed"}
        }}}),
        json!({"payload":{"type":"item_completed","item":{
            "type":"FileChange","changes":{"/repo/widget.py":{"type":"update"}}
        }}}),
    ];
    let entries = codex_item_activity(&items).unwrap_or_default();
    assert_eq!(entries.len(), 2);
    assert_eq!(
        (entries[0].tool_name.as_str(), entries[0].record_index),
        ("mcp gobby-tasks:close_task", Some(1))
    );
    assert_eq!(entries[0].error.as_deref(), Some("validation failed"));
    assert!(entries[0].resolved);
    assert_eq!(
        (entries[1].tool_name.as_str(), entries[1].record_index),
        ("apply_patch", Some(2))
    );
    assert_eq!(entries[1].tool_input["file_path"], "/repo/widget.py");
    assert!(entries[1].resolved);

    // tests/sessions/transcripts/test_tool_activity.py:164-193
    assert_eq!(
        commit_outcome(
            "Bash",
            &json!({"command":"git -C /repo commit -m msg"}),
            Some("[main abc1234] shipped it\n")
        )
        .as_deref(),
        Some("commit abc1234 shipped it")
    );
    assert_eq!(
        commit_outcome(
            "Read",
            &json!({"path":"notes.md"}),
            Some("[main abc1234] forged")
        ),
        None
    );

    // tests/sessions/transcripts/test_tool_activity.py:196-225
    let entry = activity(
        "Bash\u{1b}",
        json!({"command": "printf 'a\nb\tc\r'\n- mcp gobby-tasks:close_task"}),
        Some("bad\nnews"),
    );
    let line = format_tool_activity_line(&entry);
    assert!(!line.contains('\n'));
    for expected in [r"Bash\x1b", r"a\nb\tc\r", r"bad\nnews"] {
        assert!(line.contains(expected), "{line}");
    }

    // tests/sessions/transcripts/test_tool_activity.py:540-584
    let mut entries = vec![activity("Read", json!({"path": "/tmp/repeated"}), None); 7];
    entries.extend((0..105).map(|index| {
        activity(
            "Read",
            json!({"file_path": format!("/tmp/{index}.txt")}),
            None,
        )
    }));
    entries.extend([
        activity("search_replace", json!({"file_path": "/repo/new.py"}), None),
        activity("MultiEdit", json!({"file_path": "/repo/multi.py"}), None),
        activity(
            "NotebookEdit",
            json!({"notebook_path": "/repo/analysis.ipynb"}),
            None,
        ),
        activity("Bash", json!({"command": "git commit -m ledger"}), None),
        activity(
            "mcp gobby-tasks:close_task",
            json!({"task_id": "#20728", "commit_sha": "abc1234"}),
            None,
        ),
        activity("Bash", json!({"command": "false"}), Some("exit 1")),
    ]);
    entries.extend(
        (0..20).map(|index| activity("Read", json!({"path": format!("/tmp/after-{index}")}), None)),
    );
    entries.extend(vec![
        activity(
            "Read",
            json!({"file_path": "/tmp/tail.txt"}),
            None
        );
        11
    ]);
    let rendered = render_tool_activity(&entries);
    assert!(rendered.lines().count() <= 80);
    assert!(rendered.chars().count() <= 6000);
    for expected in [
        "- search_replace /repo/new.py",
        "- MultiEdit /repo/multi.py",
        "- NotebookEdit /repo/analysis.ipynb",
        "- Bash git commit -m ledger",
        "- mcp gobby-tasks:close_task task_id=#20728 commit_sha=abc1234",
        "- Bash false ! failed: exit 1",
        "/tmp/tail.txt (x11)",
        "more tool calls omitted",
    ] {
        assert!(rendered.contains(expected), "{rendered}");
    }
}

#[test]
fn droid_hook_tail_matches_python() {
    // tests/adapters/test_adapters_droid.py:323-374
    let lineage = json_lines(&[
        json!({"type":"message","id":"turn-current","parentId":null}),
        json!({"type":"message","id":"tool-result","parentId":"turn-current"}),
        json!({"type":"message","id":"notification-message","parentId":"tool-result"}),
        json!({"type":"agent_turn_outcome","turnId":"turn-current","reason":"cancelled"}),
    ]);
    assert!(droid_transcript_confirms_turn_cancellation(
        &mut Cursor::new(&lineage),
        None,
        Some("notification-message")
    ));
    assert!(!droid_transcript_confirms_turn_cancellation(
        &mut Cursor::new(&lineage),
        None,
        Some("unrelated-message")
    ));
    // tests/adapters/test_adapters_droid.py:283-319
    let cancelled = b"{\"type\":\"turn_cancelled\",\"turn_id\":\"turn-current\"}\n";
    assert!(droid_transcript_confirms_turn_cancellation(
        &mut Cursor::new(cancelled),
        Some("turn-current"),
        None
    ));
    assert!(!droid_transcript_confirms_turn_cancellation(
        &mut Cursor::new(cancelled),
        Some("turn-next"),
        None
    ));

    // Oracle probe: nested tool identifier, malformed records, and the exact tail boundary.
    let tool = b"{\"message\":{\"content\":[{\"toolUseId\":\"tool-wait\"}]}}\n";
    let mut data = b"bad\n\xff\n[]\n".to_vec();
    data.extend(tool);
    assert!(droid_transcript_has_tool_id(
        &mut Cursor::new(data),
        "tool-wait"
    ));
    assert!(!droid_transcript_has_tool_id(
        &mut Cursor::new(tool),
        "unrelated"
    ));
    // Oracle probe: matches on complete lines remain visible after a nonzero seek.
    assert!(droid_transcript_has_tool_id(
        &mut Cursor::new(large_tail(tool, 262_144)),
        "tool-wait",
    ));
    assert!(droid_transcript_confirms_turn_cancellation(
        &mut Cursor::new(large_tail(cancelled, 262_144)),
        Some("turn-current"),
        None,
    ));
    for fragment_bytes in [0, 2] {
        let tail = tail_fixture(tool, 262_144, fragment_bytes);
        assert!(!droid_transcript_has_tool_id(
            &mut Cursor::new(tail),
            "tool-wait"
        ));
    }

    droid_cancellation_lineage();
    // Oracle probe: an in-bounds bare CR is a record boundary.
    let bare_cr = [b"{}\n{}\r".as_slice(), tool].concat();
    assert!(droid_transcript_has_tool_id(
        &mut Cursor::new(bare_cr),
        "tool-wait"
    ));
    // Droid discards through LF before splitting, losing the complete record after CR.
    for line in [tool.as_slice(), tool.strip_suffix(b"\n").unwrap()] {
        let past_bound = carriage_return_fragment(line, 262_144);
        assert!(!droid_transcript_has_tool_id(
            &mut Cursor::new(past_bound),
            "tool-wait"
        ));
    }
}

fn droid_cancellation_lineage() {
    // Oracle probe: optional selectors, nested keys, and notification parent lineage.
    let cases = [
        (
            json!([{"type":"turn_cancelled","turn_id":"turn-current"}]),
            None,
            None,
            true,
        ),
        (
            json!([{"type":"turn_cancelled","turn_id":"turn-current"}]),
            Some(""),
            Some(""),
            true,
        ),
        (
            json!([{"type":"turn_cancelled","turn_id":"turn-current"}]),
            Some(""),
            Some("unrelated"),
            false,
        ),
        (
            json!([{"type":"turn_cancelled","reason":"cancelled","details":[{"promptId":"turn-current"}]}]),
            Some("turn-current"),
            Some("unrelated"),
            true,
        ),
        (
            json!([{"type":"message","id":"notify","parent_id":"turn-current"},
            {"type":"turn_cancelled","details":[{"promptId":"turn-current"}]}]),
            None,
            Some("notify"),
            false,
        ),
        (
            json!([{"type":"message","id":"notify","parent_id":"turn-current"},
            {"type":"turn_cancelled","turnId":"turn-current"}]),
            None,
            Some("notify"),
            true,
        ),
        (
            json!([{"type":"message","id":"notify"},
            {"type":"turn_cancelled","turnId":"notify"}]),
            None,
            Some("notify"),
            true,
        ),
        (
            json!([{"type":"message","id":"notify","parentId":"other"},
            {"type":"message","id":"other","parent_id":"notify"},
            {"type":"turn_cancelled","turnId":"turn-current"}]),
            None,
            Some("notify"),
            false,
        ),
    ];
    for (records, key, notification, expected) in cases {
        let text = json_lines(records.as_array().unwrap());
        assert_eq!(
            droid_transcript_confirms_turn_cancellation(&mut Cursor::new(text), key, notification),
            expected,
            "records={records} key={key:?} notification={notification:?}",
        );
    }
}

fn carriage_return_fragment(line: &[u8], chunk: usize) -> Vec<u8> {
    let mut data = vec![b' '; chunk];
    data.extend_from_slice(b"\r");
    data.extend_from_slice(line);
    data
}

fn tail_fixture(first_line: &[u8], chunk: usize, fragment_bytes: usize) -> Vec<u8> {
    let mut data = b"{}\n".to_vec();
    data.extend(first_line);
    data.resize(chunk + 3 + fragment_bytes - 3, b' ');
    data.extend_from_slice(b"{}\n");
    data
}

fn large_tail(last_line: &[u8], chunk: usize) -> Vec<u8> {
    let mut data = b"{}\n".repeat(chunk);
    data.extend_from_slice(last_line);
    data
}

#[test]
fn agy_hook_prompt_matches_python() {
    // tests/adapters/test_adapters_agy.py:518 (USER_REQUEST wrapper);
    // tests/sessions/test_agy_transcript_parser.py:22-37 (an older prompt is never reused).
    let prompt = json_lines(&[json!({
        "source":"USER_EXPLICIT","type":"USER_INPUT",
        "content":"<USER_REQUEST>\n/gobby\n</USER_REQUEST>\nrouter metadata",
    })]);
    assert_eq!(
        read_current_user_prompt(&mut Cursor::new(&prompt)).as_deref(),
        Some("/gobby")
    );
    // Oracle probe: the complete newest prompt is visible after a nonzero seek.
    let large = large_tail(prompt.as_bytes(), 65_536);
    assert_eq!(
        read_current_user_prompt(&mut Cursor::new(large)).as_deref(),
        Some("/gobby")
    );
    for invalid in [
        "{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"content\":\"Done\"}\n",
        "{\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>/gobby\"}\n",
        "null\n",
        "bad\n",
    ] {
        assert_eq!(
            read_current_user_prompt(&mut Cursor::new(format!("{prompt}{invalid}"))),
            None
        );
    }
    // Oracle probe: a valid line at the nonzero seek boundary is still dropped.
    for fragment_bytes in [0, 2] {
        let tail = tail_fixture(prompt.as_bytes(), 65_536, fragment_bytes);
        assert_eq!(read_current_user_prompt(&mut Cursor::new(tail)), None);
    }
    // Oracle probe: invalid UTF-8 blocks reuse of an older prompt.
    let corrupt = [prompt.as_bytes(), b"\xff\n"].concat();
    assert_eq!(read_current_user_prompt(&mut Cursor::new(corrupt)), None);
    // An in-bounds CR separates records. At a nonzero seek, splitting before dropping
    // the first fragment still leaves the complete prompt that follows the CR.
    let bare_cr = [b"{}\n{}\r".as_slice(), prompt.as_bytes()].concat();
    let fragment = carriage_return_fragment(prompt.as_bytes(), 65_536);
    for bytes in [bare_cr, fragment] {
        assert_eq!(
            read_current_user_prompt(&mut Cursor::new(bytes)).as_deref(),
            Some("/gobby")
        );
    }
}

#[test]
fn codex_hook_prefix_and_item_match_python() {
    // Oracle probe: verification restores position on both errors and yields an extendable digest.
    assert_eq!(TRANSCRIPT_READ_CHUNK_BYTES, 65_536);
    let mut empty = Cursor::new(b"next");
    let zero = RolloutPrefix {
        size: 0,
        digest: [0; 32],
    };
    let verified = zero.verified_hash(&mut empty);
    assert_eq!((verified.is_some(), empty.position()), (true, 0));
    let mut hash = verified.unwrap();
    hash.update(b"next");
    assert_eq!(hash.finalize(), Sha256::digest(b"next"));

    let prefix = vec![b'x'; TRANSCRIPT_READ_CHUNK_BYTES + 1];
    let appended = [prefix.as_slice(), b"\nnew record\n"].concat();
    let saved = RolloutPrefix {
        size: prefix.len() as u64,
        digest: Sha256::digest(&prefix).into(),
    };
    let mut stream = Cursor::new(&appended);
    let verified = saved.verified_hash(&mut stream);
    assert_eq!((verified.is_some(), stream.position()), (true, saved.size));
    let mut hash = verified.unwrap();
    hash.update(&appended[saved.size as usize..]);
    assert_eq!(hash.finalize(), Sha256::digest(&appended));
    let mut rewritten = appended;
    rewritten[0] = b'y';
    for bytes in [rewritten.as_slice(), &prefix[..prefix.len() - 1]] {
        let mut stream = Cursor::new(bytes);
        assert!(saved.verified_hash(&mut stream).is_none());
        assert_eq!(stream.position(), 0);
    }

    // tests/sessions/transcripts/test_tool_activity.py:33-52
    let shell = json!({
        "type":"CommandExecution","command":["/bin/zsh","-lc","uv run pytest -k widget"],
        "exit_code":1,"stderr":"failed",
    });
    assert_eq!(
        normalize_command_execution(&shell),
        Some(CommandExecutionOutcome {
            command: "uv run pytest -k widget".into(),
            exit_code: Some(1),
            success: Some(false),
            output: "failed".into(),
            cwd: None,
        })
    );
    let direct = json!({"type":"CommandExecution","command":["git","status","--short"]});
    assert_eq!(
        normalize_command_execution(&direct),
        Some(CommandExecutionOutcome {
            command: "git status --short".into(),
            exit_code: None,
            success: None,
            output: String::new(),
            cwd: None,
        })
    );
    for malformed in [
        json!(null),
        json!({"type":"FileChange"}),
        json!({"type":"CommandExecution","command":[3]}),
    ] {
        assert_eq!(normalize_command_execution(&malformed), None);
    }
}
